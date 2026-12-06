//! Immutable rewrite policy extracted from one registered table.
//!
//! A managed rewrite has exactly two sources of truth for *how* it should
//! rewrite: the table's own registered geometry, and the operator limits this
//! Forge owner was validated with. [`ForgeTablePolicy`] is where those two meet
//! and are checked against each other once, before any attempt is admitted, so
//! every later step — selection, grouping, writing — runs against terms that
//! were already proven consistent rather than clamped silently at the point of
//! use.

use std::collections::HashMap;
use std::sync::Arc;

use iceberg::spec::{TableMetadata, TableProperties};
use iceberg::table::Table;
use iceberg_compaction_core::compaction::{CompactionPlan, CompactionPlanner};
use iceberg_compaction_core::config::{
    BinPackConfig, CompactionConfig, CompactionExecutionConfig, CompactionExecutionConfigBuilder,
    CompactionPlanningConfig, FileGroupScope, FilesWithDeletesConfig, FullCompactionConfig,
    GroupFilters, GroupingStrategy, SmallFilesConfig,
};
use iceberg_compaction_core::file_selection::{FileSelector, PlanStrategy};
use iceberg_compaction_core::managed::{SelectedFile, SelectionReport, SelectionStrategyKind};
use wyrd_spec::DataTenantId;

use crate::catalog::layout::forge_data_location;
use crate::forge::compact::ForgeConfig;
use crate::forge::error::ForgeError;
use crate::forge::settings::ForgeCompactionType;

/// Per-partition file-count divisor for `iceberg-compaction-core` parallelism
/// sizing under `BinPack` grouping.
///
/// `iceberg-compaction-core` computes
/// `input_parallelism = max(partition_by_size, ceil(files / max_file_count_per_partition)).min(max_input_parallelism)`,
/// and for a target-sized `BinPack` group `partition_by_size` is `1`. Setting
/// this to `1` lets each multi-file `BinPack` group scale its
/// `recommended_executor_parallelism()` cleanly to
/// `min(file_count, max_plan_parallelism)`.
const BINPACK_MAX_FILE_COUNT_PER_PARTITION: usize = 1;

/// `RisingWave`'s Iceberg sink `delete_files_count_threshold` default.
const DELETE_FILES_COUNT_THRESHOLD: usize = 256;

/// Minimum files in one explicit `SmallFiles` group.
///
/// Two, so a lone small file in its partition waits for a partner rather than
/// being rewritten alone, which would only copy it.
const SMALL_FILES_MIN_GROUP_FILE_COUNT: usize = 2;

/// Upstream Auto's minimum small-file count for a small-file plan.
const AUTO_MIN_SMALL_FILES: usize = 5;

/// Upstream Auto's minimum delete-heavy file count for a delete plan.
const AUTO_MIN_DELETE_HEAVY_FILES: usize = 1;

/// Iceberg property naming the encoded row-group target for Parquet writers.
///
/// Held separately from the file target on purpose: a row group is the unit a
/// reader prunes and buffers, while a file is the unit the catalog tracks.
/// Conflating them either produces one enormous row group per file or forces a
/// file to roll at every row group.
const ROW_GROUP_TARGET_PROPERTY: &str = TableProperties::PROPERTY_PARQUET_ROW_GROUP_SIZE_BYTES;

/// Default encoded row-group target when the table declares none.
///
/// The same soft 128 MiB target Scribe's staged writer uses, so a table's row
/// groups keep one shape from staging through compaction.
const ROW_GROUP_TARGET_DEFAULT: u64 =
    crate::parquet::writer_properties::BIFROST_ROW_GROUP_TARGET_BYTES as u64;

/// Iceberg property naming the target size of a newly written data file.
const FILE_TARGET_PROPERTY: &str = TableProperties::PROPERTY_WRITE_TARGET_FILE_SIZE_BYTES;

/// Multiplier the managed core applies to derive its oversized ceiling.
///
/// Mirrored here only so this owner can refuse a target whose ceiling would
/// overflow *before* the core is constructed, which is the difference between a
/// refusal an operator can read and a failure deep inside planning.
const OVERSIZED_CEILING_PERCENT: u64 = 180;

/// Reports whether `bytes` is a file target a table may declare at registration.
///
/// Registration cannot see a worker's operator limits, so it checks only what
/// holds under every deployment: the target is representable on this platform,
/// its oversized ceiling does not overflow, and it is at least the default
/// row-group target a newly registered table writes with. The small-file
/// threshold is a share of the target, so it sits below any admitted target.
/// [`ForgeTablePolicy::extract`] re-checks the full table and worker
/// combination at planning.
#[must_use]
pub(crate) fn registrable_target_file_size_bytes(bytes: u64) -> bool {
    bytes >= ROW_GROUP_TARGET_DEFAULT
        && bytes.checked_mul(OVERSIZED_CEILING_PERCENT).is_some()
        && usize::try_from(bytes).is_ok()
}

/// The complete, already-consistent terms one managed rewrite executes under.
///
/// Every field is derived, never defaulted at the point of use: the identity
/// triple and both size targets come from the table, the small-file threshold
/// is the operator's percentage of the table's resolved file target, and the
/// data location is the Forge path of the selected table version. Construction
/// is the only place these can disagree, so construction is where they are
/// checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeTablePolicy {
    /// Target size of one rewritten data file, passed through unchanged.
    pub(crate) target_file_size_bytes: u64,
    /// Independent encoded row-group target applied to the Parquet writer.
    pub(crate) row_group_target_bytes: u64,
    /// Size below which a live file is a small-file candidate: the operator's
    /// percentage of [`Self::target_file_size_bytes`], rounded down.
    pub(crate) small_file_threshold_bytes: u64,
    /// Maximum input and output parallelism a single planned group may request
    /// from `iceberg-compaction-core`, initialized from
    /// [`ForgeConfig::max_plan_parallelism`] and bounded by the admitting
    /// worker's `max_task_parallelism`.
    pub(crate) max_plan_parallelism: usize,
    /// Current schema a produced file must carry to be considered settled.
    pub(crate) schema_id: i32,
    /// Current partition spec a produced file must carry.
    pub(crate) partition_spec_id: i32,
    /// Current sort order a produced file must carry.
    pub(crate) sort_order_id: i32,
    /// Table version whose definition the attempt selected for its outputs.
    ///
    /// Selected once, here, so execution, publication, lineage, and retry
    /// revalidation all name the same complete definition.
    pub(crate) table_version: wyrd_spec::vala::ids::TableVersion,
    /// Base location beneath which every rewrite output is written: the
    /// selected version's [`forge_data_location`].
    pub(crate) data_location: String,
}

impl ForgeTablePolicy {
    /// Derives one attempt's policy from a loaded table and validated limits.
    ///
    /// The file target is the `write.target-file-size-bytes` property the
    /// table's definition stores; creation resolved an omitted target to the
    /// deployment default then, so a later deployment change never moves an
    /// existing version's geometry. It is read here once; execution,
    /// publication, and audit all read this policy's value.
    /// The small-file threshold is
    /// [`ForgeConfig::small_file_threshold_percent`] of that resolved target,
    /// so it moves with a declared target.
    ///
    /// There is no admitted-memory term. Execution charges the shared Bifrost
    /// memory root as it grows, so a row-group target is never checked
    /// against a per-plan grant.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::InvalidConfig`] when the definition stores no
    /// file target, when a declared size is unparseable or zero, when the
    /// small-file threshold is not strictly below the file target, when the
    /// row-group target exceeds the file target, when the configured per-plan
    /// parallelism is zero, when the file target cannot be represented on this
    /// platform or would overflow the core's oversized ceiling, or when the
    /// metadata declares no canonical table version.
    pub(crate) fn extract(
        metadata: &TableMetadata,
        config: &ForgeConfig,
    ) -> Result<Self, ForgeError> {
        let properties = metadata.properties();
        let target_file_size_bytes = declared_bytes(properties, FILE_TARGET_PROPERTY, None)?;
        let row_group_target_bytes = declared_bytes(
            properties,
            ROW_GROUP_TARGET_PROPERTY,
            Some(ROW_GROUP_TARGET_DEFAULT),
        )?;
        let table_version = crate::catalog::layout::table_version(metadata.location(), metadata)
            .map_err(|error| ForgeError::InvalidConfig {
                detail: error.to_string(),
            })?;
        let policy = Self {
            target_file_size_bytes,
            row_group_target_bytes,
            small_file_threshold_bytes: percent_of(
                target_file_size_bytes,
                config.small_file_threshold_percent,
            ),
            max_plan_parallelism: config.max_plan_parallelism,
            schema_id: metadata.current_schema_id(),
            partition_spec_id: metadata.default_partition_spec_id(),
            sort_order_id: i32::try_from(metadata.default_sort_order().order_id).map_err(|_| {
                ForgeError::InvalidConfig {
                    detail: format!(
                        "table declares sort order id {} outside the Iceberg data-file range",
                        metadata.default_sort_order().order_id
                    ),
                }
            })?,
            table_version,
            data_location: forge_data_location(metadata.location(), table_version),
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Rejects every geometry a rewrite could not honestly execute under.
    ///
    /// Separate from [`Self::extract`] so the invariants are stated once and
    /// can be exercised directly against a constructed policy rather than only
    /// through a table.
    ///
    /// # Errors
    ///
    /// See [`Self::extract`]; this method raises exactly those conditions.
    fn validate(&self) -> Result<(), ForgeError> {
        let refuse = |detail: String| Err(ForgeError::InvalidConfig { detail });
        if self.target_file_size_bytes == 0 {
            return refuse("rewrite target file size must be positive".to_owned());
        }
        if self.row_group_target_bytes == 0 {
            return refuse("rewrite row-group target must be positive".to_owned());
        }
        if self.small_file_threshold_bytes == 0 {
            return refuse("rewrite small-file threshold must be positive".to_owned());
        }
        if self.max_plan_parallelism == 0 {
            return refuse("rewrite max plan parallelism must be positive".to_owned());
        }
        if self.small_file_threshold_bytes >= self.target_file_size_bytes {
            return refuse(format!(
                "small-file threshold {} must be below the target file size {}",
                self.small_file_threshold_bytes, self.target_file_size_bytes
            ));
        }
        if self.row_group_target_bytes > self.target_file_size_bytes {
            return refuse(format!(
                "row-group target {} must not exceed the target file size {}",
                self.row_group_target_bytes, self.target_file_size_bytes
            ));
        }
        if self
            .target_file_size_bytes
            .checked_mul(OVERSIZED_CEILING_PERCENT)
            .is_none()
        {
            return refuse(format!(
                "target file size {} overflows the oversized ceiling",
                self.target_file_size_bytes
            ));
        }
        if usize::try_from(self.target_file_size_bytes).is_err() {
            return refuse(format!(
                "target file size {} exceeds this platform",
                self.target_file_size_bytes
            ));
        }
        Ok(())
    }

    /// Returns a copy of this policy whose per-plan parallelism is bounded by
    /// `worker_max_parallelism` (clamped to at least one) so no planned group
    /// can exceed the admitting worker's `max_task_parallelism`.
    #[must_use]
    pub(crate) fn with_max_plan_parallelism(mut self, worker_max_parallelism: usize) -> Self {
        self.max_plan_parallelism = self.max_plan_parallelism.min(worker_max_parallelism.max(1));
        self
    }

    /// Computes the per-partition size floor passed to `iceberg-compaction-core`
    /// (`target_file_size_bytes / max_plan_parallelism`, clamped to at least 1).
    ///
    /// Note that in the pinned `iceberg-compaction-core` parallelism calculator,
    /// `recommended_executor_parallelism()` does not read
    /// `min_size_per_partition`; multi-file `BinPack` parallelism scaling is
    /// driven by [`BINPACK_MAX_FILE_COUNT_PER_PARTITION`].
    #[must_use]
    fn min_size_per_partition(&self) -> u64 {
        let divisor = u64::try_from(self.max_plan_parallelism)
            .unwrap_or(u64::MAX)
            .max(1);
        (self.target_file_size_bytes / divisor).max(1)
    }

    /// Builds Forge's planning configuration for one task type.
    ///
    /// Uses `GroupingStrategy::BinPack(BinPackConfig::new(target_file_size_bytes))`
    /// across `Full`, `SmallFiles`, and `FilesWithDeletes` so large partitions
    /// split into target-sized groups instead of one monolithic plan, and sets
    /// `max_file_count_per_partition = BINPACK_MAX_FILE_COUNT_PER_PARTITION`
    /// (`1`) so `iceberg-compaction-core` scales each multi-file `BinPack`
    /// group's `recommended_executor_parallelism()` up to
    /// `max_plan_parallelism`. Copy-on-write forces `Full` candidate selection
    /// across the whole table while grouping candidates by physical partition
    /// and partition spec (`FileGroupScope::Partition`) so planning never
    /// crosses partition or spec boundaries.
    ///
    /// An explicit `SmallFiles` task keeps only groups of at least
    /// [`SMALL_FILES_MIN_GROUP_FILE_COUNT`] files, so a lone staged or
    /// remainder file waits for a partner instead of being rewritten into a
    /// copy of itself. `Auto`'s small-file candidate keeps no group filter.
    #[must_use]
    pub(crate) fn planning(
        &self,
        compaction_type: ForgeCompactionType,
        copy_on_write: bool,
    ) -> ForgeTaskPlanning {
        let compaction_type = if copy_on_write {
            ForgeCompactionType::Full
        } else {
            compaction_type
        };
        match compaction_type {
            ForgeCompactionType::Full => {
                ForgeTaskPlanning::Explicit(CompactionPlanningConfig::Full(FullCompactionConfig {
                    target_file_size_bytes: self.target_file_size_bytes,
                    min_size_per_partition: self.min_size_per_partition(),
                    max_file_count_per_partition: BINPACK_MAX_FILE_COUNT_PER_PARTITION,
                    max_input_parallelism: self.max_plan_parallelism,
                    max_output_parallelism: self.max_plan_parallelism,
                    enable_heuristic_output_parallelism: false,
                    grouping_strategy: GroupingStrategy::BinPack(BinPackConfig::new(
                        self.target_file_size_bytes,
                    )),
                    file_group_scope: FileGroupScope::Partition,
                    max_file_sequence_number: None,
                }))
            }
            ForgeCompactionType::SmallFiles => ForgeTaskPlanning::Explicit(
                CompactionPlanningConfig::SmallFiles(SmallFilesConfig {
                    group_filters: Some(GroupFilters {
                        min_group_file_count: Some(SMALL_FILES_MIN_GROUP_FILE_COUNT),
                        ..GroupFilters::default()
                    }),
                    ..self.small_files()
                }),
            ),
            ForgeCompactionType::FilesWithDelete => ForgeTaskPlanning::Explicit(
                CompactionPlanningConfig::FilesWithDeletes(self.files_with_deletes()),
            ),
            ForgeCompactionType::Auto => ForgeTaskPlanning::Auto {
                files_with_deletes: self.files_with_deletes(),
                small_files: self.small_files(),
            },
        }
    }

    /// `SmallFiles` `BinPack` configuration under this policy.
    fn small_files(&self) -> SmallFilesConfig {
        SmallFilesConfig {
            target_file_size_bytes: self.target_file_size_bytes,
            min_size_per_partition: self.min_size_per_partition(),
            max_file_count_per_partition: BINPACK_MAX_FILE_COUNT_PER_PARTITION,
            max_input_parallelism: self.max_plan_parallelism,
            max_output_parallelism: self.max_plan_parallelism,
            enable_heuristic_output_parallelism: false,
            small_file_threshold_bytes: self.small_file_threshold_bytes,
            grouping_strategy: GroupingStrategy::BinPack(BinPackConfig::new(
                self.target_file_size_bytes,
            )),
            file_group_scope: FileGroupScope::Partition,
            max_file_sequence_number: None,
            group_filters: None,
        }
    }

    /// `FilesWithDelete` `BinPack` configuration under this policy.
    fn files_with_deletes(&self) -> FilesWithDeletesConfig {
        FilesWithDeletesConfig {
            target_file_size_bytes: self.target_file_size_bytes,
            min_size_per_partition: self.min_size_per_partition(),
            max_file_count_per_partition: BINPACK_MAX_FILE_COUNT_PER_PARTITION,
            max_input_parallelism: self.max_plan_parallelism,
            max_output_parallelism: self.max_plan_parallelism,
            enable_heuristic_output_parallelism: false,
            grouping_strategy: GroupingStrategy::BinPack(BinPackConfig::new(
                self.target_file_size_bytes,
            )),
            file_group_scope: FileGroupScope::Partition,
            max_file_sequence_number: None,
            min_delete_file_count_threshold: DELETE_FILES_COUNT_THRESHOLD,
            group_filters: None,
        }
    }

    /// Builds the complete core configuration one plan executes under.
    ///
    /// `data_file_prefix` is the attempt identity, which is what makes every
    /// object an attempt produced attributable to it by path alone.
    /// `time_column` is the table's time column, which the shared writer recipe
    /// encodes without a dictionary. `tenant`
    /// is the table binding's tenant, stamped into every output footer.
    /// `planning` is carried only because the core's configuration requires
    /// one; a rewrite reads the execution terms alone.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::InvalidConfig`] when the derived execution
    /// configuration cannot be built, which can only happen if a required
    /// builder term is left unset.
    pub(crate) fn to_core_config(
        &self,
        planning: CompactionPlanningConfig,
        data_file_prefix: String,
        time_column: &str,
        bloom_columns: &[String],
        max_concurrent_closes: usize,
        tenant: DataTenantId,
    ) -> Result<Arc<CompactionConfig>, ForgeError> {
        let execution: CompactionExecutionConfig = CompactionExecutionConfigBuilder::default()
            .target_file_size_bytes(self.target_file_size_bytes)
            .data_file_prefix(data_file_prefix)
            .max_concurrent_closes(max_concurrent_closes)
            .write_parquet_properties(crate::parquet::bifrost_rewrite_writer_properties(
                self.row_group_target_bytes,
                time_column,
                bloom_columns,
                tenant,
            ))
            .variant_shredding(crate::parquet::BIFROST_VARIANT_SHREDDING)
            // One runner executes exactly one plan, so the core's own
            // multi-plan concurrency is never used. Memory and spill are left
            // unset here because they come from the attempt's governed
            // `ManagedExecutionContext`, not from this configuration.
            .max_concurrent_compaction_plans(1)
            .build()
            .map_err(|error| ForgeError::InvalidConfig {
                detail: format!("Forge rewrite execution configuration is incomplete: {error}"),
            })?;
        Ok(Arc::new(CompactionConfig::new(planning, execution)))
    }
}

/// `RisingWave`'s per-task planning choice: one explicit mode, or Auto.
///
/// Auto is not planned by the pinned fork, whose Auto selector diverges from
/// upstream; [`Self::plan`] ports upstream's `AutoCompactionPlanner` instead.
#[derive(Debug, Clone)]
pub(crate) enum ForgeTaskPlanning {
    /// Full, `SmallFiles` or `FilesWithDeletes`, planned by the core as is.
    Explicit(CompactionPlanningConfig),
    /// Upstream Auto: delete-heavy plans first, else small-file plans.
    Auto {
        /// Configuration used when enough delete-heavy files exist.
        files_with_deletes: FilesWithDeletesConfig,
        /// Configuration used when enough small files exist.
        small_files: SmallFilesConfig,
    },
}

impl ForgeTaskPlanning {
    /// Plans one loaded table's branch and reports what was selected.
    ///
    /// Auto follows upstream `AutoCompactionPlanner` at nimtable `74bdc45`
    /// (`compaction/auto.rs:130-300`): one scan; nothing for a table with at
    /// most one data file; a delete-heavy candidate when at least one file
    /// carries the delete threshold, a small-file candidate when at least five
    /// files are small; the delete-heavy plans win when nonempty, otherwise
    /// the small-file plans. Every plan is bound to `branch` at its snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Catalog`] when the branch has no snapshot, the
    /// manifests cannot be read, or the core refuses its configuration.
    pub(crate) async fn plan(
        &self,
        table: &Table,
        branch: &str,
    ) -> Result<(Vec<CompactionPlan>, SelectionReport), ForgeError> {
        let core_error = |error: iceberg_compaction_core::CompactionError| {
            ForgeError::Catalog(iceberg::Error::new(
                iceberg::ErrorKind::Unexpected,
                format!("Forge managed planning failed: {error}"),
            ))
        };
        let (files_with_deletes, small_files) = match self {
            Self::Explicit(config) => {
                return CompactionPlanner::new(config.clone())
                    .plan_compaction_with_report(table, branch)
                    .await
                    .map_err(core_error);
            }
            Self::Auto {
                files_with_deletes,
                small_files,
            } => (files_with_deletes, small_files),
        };
        let snapshot_id = table
            .metadata()
            .snapshot_for_ref(branch)
            .map(|snapshot| snapshot.snapshot_id())
            .ok_or_else(|| ForgeError::Invariant {
                detail: format!("branch '{branch}' has no snapshot to plan from"),
            })?;
        let tasks = FileSelector::scan_data_files(table, snapshot_id)
            .await
            .map_err(core_error)?;
        let small = tasks
            .iter()
            .filter(|task| task.length < small_files.small_file_threshold_bytes)
            .count();
        let delete_heavy = tasks
            .iter()
            .filter(|task| task.deletes.len() >= files_with_deletes.min_delete_file_count_threshold)
            .count();
        let candidates = auto_candidates(tasks.len(), small, delete_heavy)
            .into_iter()
            .map(|kind| {
                let config = if kind == SelectionStrategyKind::UpstreamFilesWithDeletes {
                    CompactionPlanningConfig::FilesWithDeletes(files_with_deletes.clone())
                } else {
                    CompactionPlanningConfig::SmallFiles(small_files.clone())
                };
                (config, kind)
            });
        for (config, kind) in candidates {
            let plans = FileSelector::group_tasks_with_strategy(
                tasks.clone(),
                PlanStrategy::from(&config),
                &config,
            )
            .map_err(core_error)?
            .into_iter()
            .map(|group| CompactionPlan::new(group, branch.to_owned(), snapshot_id))
            .filter(CompactionPlan::has_files)
            .collect::<Vec<_>>();
            if !plans.is_empty() {
                return Ok((plans.clone(), selection_report(kind, snapshot_id, &plans)?));
            }
        }
        Ok((
            Vec::new(),
            selection_report(SelectionStrategyKind::UpstreamAuto, snapshot_id, &[])?,
        ))
    }
}

/// Returns upstream Auto's candidate strategies for one scanned snapshot, in
/// the order [`ForgeTaskPlanning::plan`] tries them.
///
/// This is nimtable `74bdc45`'s table-wide gate (`config/mod.rs:596-660`,
/// `compaction/auto.rs:131-202`): a snapshot with at most one data file has
/// no candidate; a delete-heavy candidate exists once
/// [`AUTO_MIN_DELETE_HEAVY_FILES`] files carry the delete threshold, and it
/// precedes a small-file candidate, which exists once
/// [`AUTO_MIN_SMALL_FILES`] files are small. The caller takes the first
/// candidate whose plans are nonempty, so delete-heavy work wins.
fn auto_candidates(
    total_files: usize,
    small_files: usize,
    delete_heavy_files: usize,
) -> Vec<SelectionStrategyKind> {
    let mut candidates = Vec::new();
    if total_files <= 1 {
        return candidates;
    }
    if delete_heavy_files >= AUTO_MIN_DELETE_HEAVY_FILES {
        candidates.push(SelectionStrategyKind::UpstreamFilesWithDeletes);
    }
    if small_files >= AUTO_MIN_SMALL_FILES {
        candidates.push(SelectionStrategyKind::UpstreamSmallFiles);
    }
    candidates
}

/// Builds the selection report one upstream strategy's plans describe.
///
/// # Errors
///
/// Returns [`ForgeError::Invariant`] when the core refuses the report.
fn selection_report(
    kind: SelectionStrategyKind,
    snapshot_id: i64,
    plans: &[CompactionPlan],
) -> Result<SelectionReport, ForgeError> {
    let reason = kind.uniform_reason();
    let selected = plans
        .iter()
        .flat_map(|plan| plan.file_group.data_files.iter())
        .map(|task| SelectedFile {
            file_path: task.data_file_path.clone(),
            reason,
        })
        .collect();
    SelectionReport::new(kind, snapshot_id, selected).map_err(|error| ForgeError::Invariant {
        detail: format!("Forge selection report is not canonical: {error}"),
    })
}

/// Returns `percent` percent of `bytes`, rounded down, without overflow.
///
/// Splitting `bytes` into its hundreds and remainder keeps every intermediate
/// product within `u64` for any target and any percentage below 256.
fn percent_of(bytes: u64, percent: u8) -> u64 {
    let percent = u64::from(percent);
    bytes / 100 * percent + bytes % 100 * percent / 100
}

/// Reads one declared byte-valued table property, or its documented default.
///
/// # Errors
///
/// Returns [`ForgeError::InvalidConfig`] when the property is absent and has
/// no default, or is present but is not a base-ten unsigned integer, because
/// silently falling back would execute under geometry the table did not
/// declare.
fn declared_bytes(
    properties: &HashMap<String, String>,
    key: &str,
    default: Option<u64>,
) -> Result<u64, ForgeError> {
    match properties.get(key) {
        None => default.ok_or_else(|| ForgeError::InvalidConfig {
            detail: format!("table definition stores no {key}"),
        }),
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|error| ForgeError::InvalidConfig {
                detail: format!("table property {key}={raw:?} is not a byte count: {error}"),
            }),
    }
}

#[cfg(test)]
mod tests {
    use SelectionStrategyKind::{UpstreamFilesWithDeletes, UpstreamSmallFiles};

    use super::*;

    /// Builds table metadata carrying an explicit Forge geometry.
    ///
    /// Registration is reproduced rather than mocked: the location, the table
    /// version, the file target creation resolves when none is declared, and
    /// both size properties are the exact strings the catalog writes, so a policy that reads them wrongly fails here rather than in a
    /// tier-2 run.
    ///
    /// # Panics
    ///
    /// Panics when the fixture schema or metadata cannot be built, which is a
    /// construction invariant of the test rather than an input.
    fn metadata_with(mut properties: Vec<(&str, &str)>) -> TableMetadata {
        if !properties
            .iter()
            .any(|(key, _)| *key == FILE_TARGET_PROPERTY)
        {
            // Creation stores the 2 GiB compiled deployment default.
            properties.push((FILE_TARGET_PROPERTY, "2147483648"));
        }
        metadata_declaring(properties)
    }

    /// Builds table metadata storing exactly `properties` plus table version
    /// 1 unless one is given, so a definition missing a creation-resolved
    /// property can be built.
    ///
    /// # Panics
    ///
    /// Panics when the fixture schema or metadata cannot be built.
    fn metadata_declaring(properties: Vec<(&str, &str)>) -> TableMetadata {
        let schema = iceberg::spec::Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                iceberg::spec::NestedField::required(
                    1,
                    "value",
                    iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::Long),
                )
                .into(),
            ])
            .build()
            .expect("fixture schema");
        let location = "file:///warehouse/tenant/table";
        let mut declared: HashMap<String, String> = properties
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        declared
            .entry(crate::catalog::TABLE_VERSION_PROPERTY.to_owned())
            .or_insert_with(|| "1".to_owned());
        iceberg::spec::TableMetadataBuilder::new(
            schema,
            iceberg::spec::PartitionSpec::unpartition_spec(),
            iceberg::spec::SortOrder::unsorted_order(),
            location.to_owned(),
            iceberg::spec::FormatVersion::V3,
            declared,
        )
        .expect("fixture metadata builder")
        .build()
        .expect("fixture metadata")
        .metadata
    }

    /// A validated Forge owner configuration with the default threshold share.
    fn limits() -> ForgeConfig {
        ForgeConfig::default()
    }

    /// The declared file target survives every hop, and stays its own term.
    ///
    /// This is the pass-through claim: the target the table declared reaches
    /// both the selection policy and the execution configuration byte for byte,
    /// and the row-group target stays a separate, smaller term rather than
    /// being conflated with it. Clamping the target to the admitted memory, or
    /// reusing one term for both, would change the selection boundary and the
    /// file geometry without any operator asking for it. The file target is
    /// the one the definition stores — creation resolved an omitted one to
    /// the deployment default, 2 GiB unless the operator moved it — so moving
    /// the deployment default later changes nothing; a definition storing none
    /// is refused. An undeclared row-group target is the Iceberg default.
    ///
    /// # Panics
    ///
    /// Panics when a declared geometry is refused, when either declared target
    /// is altered or conflated on its way to the selection policy or execution
    /// configuration, when a moved deployment default changes a stored
    /// target, or when a definition storing no target is not refused.
    #[test]
    fn forge_table_policy_preserves_declared_target_geometry() {
        let metadata = metadata_with(vec![
            (FILE_TARGET_PROPERTY, "268435456"),
            (ROW_GROUP_TARGET_PROPERTY, "134217728"),
        ]);
        let policy = ForgeTablePolicy::extract(&metadata, &limits())
            .expect("declared geometry is admissible");

        assert_eq!(policy.target_file_size_bytes, 268_435_456);
        assert_eq!(policy.row_group_target_bytes, 134_217_728);
        let ForgeTaskPlanning::Explicit(CompactionPlanningConfig::SmallFiles(selection)) =
            policy.planning(ForgeCompactionType::SmallFiles, false)
        else {
            panic!("small-files planning is explicit");
        };
        assert_eq!(
            selection.target_file_size_bytes, 268_435_456,
            "the declared target reaches selection unchanged"
        );
        let config = policy
            .to_core_config(
                CompactionPlanningConfig::default(),
                "attempt".to_owned(),
                "event_time",
                &["value".to_owned()],
                2,
                wyrd_spec::DataTenantId::new_v7(),
            )
            .expect("core configuration builds");
        assert_eq!(
            config.execution.target_file_size_bytes, 268_435_456,
            "the declared target reaches execution unchanged"
        );
        assert_eq!(
            config
                .execution
                .write_parquet_properties
                .max_row_group_bytes(),
            Some(134_217_728),
            "the row-group target stays an independent writer term"
        );
        assert_ne!(
            u64::try_from(
                config
                    .execution
                    .write_parquet_properties
                    .max_row_group_bytes()
                    .expect("a row-group ceiling is set")
            )
            .expect("row-group ceiling fits"),
            config.execution.target_file_size_bytes,
            "the file target and the row-group target are not one term"
        );

        let unset = ForgeTablePolicy::extract(&metadata_with(Vec::new()), &limits())
            .expect("a creation-resolved target is admissible");
        assert_eq!(unset.target_file_size_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(unset.row_group_target_bytes, 128 * 1024 * 1024);
        let moved = ForgeConfig {
            default_target_file_size_bytes: 256 * 1024 * 1024,
            ..limits()
        };
        for table in [&metadata_with(Vec::new()), &metadata] {
            assert_eq!(
                ForgeTablePolicy::extract(table, &moved)
                    .expect("a moved deployment default is admissible")
                    .target_file_size_bytes,
                ForgeTablePolicy::extract(table, &limits())
                    .expect("stored geometry is admissible")
                    .target_file_size_bytes,
                "a moved deployment default never changes a stored definition's target"
            );
        }
        assert!(
            matches!(
                ForgeTablePolicy::extract(&metadata_declaring(Vec::new()), &limits()),
                Err(ForgeError::InvalidConfig { .. })
            ),
            "a definition storing no target is refused, not given today's default"
        );
    }

    /// Each task type maps to `RisingWave`'s runner configuration, and
    /// copy-on-write forces `Full` candidate selection across the table while
    /// preserving partition/spec grouping boundaries.
    ///
    /// # Panics
    /// Panics when a task type maps to the wrong planner, scope, or runner term.
    #[test]
    fn forge_table_policy_plans_risingwave_task_types() {
        let policy = ForgeTablePolicy::extract(&metadata_with(Vec::new()), &limits())
            .expect("default geometry is admissible");
        let ForgeTaskPlanning::Explicit(CompactionPlanningConfig::Full(full)) =
            policy.planning(ForgeCompactionType::Full, false)
        else {
            panic!("full planning is explicit");
        };
        assert_eq!(full.file_group_scope, FileGroupScope::Partition);
        assert_eq!(full.max_input_parallelism, policy.max_plan_parallelism);
        assert_eq!(full.max_output_parallelism, policy.max_plan_parallelism);
        assert_eq!(full.min_size_per_partition, policy.min_size_per_partition());
        assert_eq!(
            full.grouping_strategy,
            GroupingStrategy::BinPack(BinPackConfig::new(policy.target_file_size_bytes))
        );
        assert!(!full.enable_heuristic_output_parallelism);
        for requested in [
            ForgeCompactionType::Auto,
            ForgeCompactionType::SmallFiles,
            ForgeCompactionType::FilesWithDelete,
            ForgeCompactionType::Full,
        ] {
            let ForgeTaskPlanning::Explicit(CompactionPlanningConfig::Full(cow)) =
                policy.planning(requested, true)
            else {
                panic!("copy-on-write forces full planning for {requested:?}");
            };
            assert_eq!(cow.file_group_scope, FileGroupScope::Partition);
        }
        let ForgeTaskPlanning::Explicit(CompactionPlanningConfig::FilesWithDeletes(deletes)) =
            policy.planning(ForgeCompactionType::FilesWithDelete, false)
        else {
            panic!("files-with-delete planning is explicit");
        };
        assert_eq!(
            deletes.min_delete_file_count_threshold,
            DELETE_FILES_COUNT_THRESHOLD
        );
        assert_eq!(
            deletes.grouping_strategy,
            GroupingStrategy::BinPack(BinPackConfig::new(policy.target_file_size_bytes))
        );
        let ForgeTaskPlanning::Explicit(CompactionPlanningConfig::SmallFiles(small)) =
            policy.planning(ForgeCompactionType::SmallFiles, false)
        else {
            panic!("small-files planning is explicit");
        };
        assert_eq!(
            small.grouping_strategy,
            GroupingStrategy::BinPack(BinPackConfig::new(policy.target_file_size_bytes))
        );
        assert!(matches!(
            policy.planning(ForgeCompactionType::Auto, false),
            ForgeTaskPlanning::Auto { .. }
        ));
    }

    /// Registration admits exactly the targets planning can honor under the
    /// default threshold and row-group target.
    ///
    /// # Panics
    /// Panics when a boundary target is classified wrongly.
    #[test]
    fn registrable_targets_clear_the_row_group_target_and_ceiling() {
        assert!(!registrable_target_file_size_bytes(0));
        assert!(!registrable_target_file_size_bytes(
            ROW_GROUP_TARGET_DEFAULT - 1
        ));
        assert!(registrable_target_file_size_bytes(ROW_GROUP_TARGET_DEFAULT));
        assert!(registrable_target_file_size_bytes(1 << 30));
        assert!(!registrable_target_file_size_bytes(u64::MAX));
        let registered = metadata_with(vec![(
            FILE_TARGET_PROPERTY,
            &ROW_GROUP_TARGET_DEFAULT.to_string(),
        )]);
        ForgeTablePolicy::extract(&registered, &ForgeConfig::default())
            .expect("the smallest registrable target plans under default limits");
    }

    /// Every impossible geometry is refused before any planning happens.
    ///
    /// One case per way the geometry can be impossible: a zero target, a
    /// non-numeric target, a target whose threshold share rounds to zero, a row-group
    /// target above the file target, a target whose oversized ceiling overflows,
    /// and a table version that is not canonical. Each is
    /// a condition under which an admitted attempt could only produce wrong or
    /// no work, so the refusal belongs at extraction rather than mid-rewrite.
    ///
    /// # Panics
    ///
    /// Panics when any impossible geometry is admitted or refused with a
    /// different error, or when the smallest registrable target is refused.
    #[test]
    fn forge_table_policy_rejects_impossible_geometry() {
        assert!(matches!(
            ForgeTablePolicy::extract(&metadata_with(vec![(FILE_TARGET_PROPERTY, "0")]), &limits(),),
            Err(ForgeError::InvalidConfig { .. })
        ));
        assert!(matches!(
            ForgeTablePolicy::extract(
                &metadata_with(vec![(FILE_TARGET_PROPERTY, "not-a-number")]),
                &limits(),
            ),
            Err(ForgeError::InvalidConfig { .. })
        ));
        assert!(
            matches!(
                ForgeTablePolicy::extract(
                    &metadata_with(vec![
                        (FILE_TARGET_PROPERTY, "1"),
                        (ROW_GROUP_TARGET_PROPERTY, "1"),
                    ]),
                    &limits(),
                ),
                Err(ForgeError::InvalidConfig { detail }) if detail.contains("small-file threshold")
            ),
            "a target too small to leave a positive threshold share selects nothing"
        );
        assert!(
            matches!(
                ForgeTablePolicy::extract(
                    &metadata_with(vec![
                        (FILE_TARGET_PROPERTY, "67108864"),
                        (ROW_GROUP_TARGET_PROPERTY, "134217728"),
                    ]),
                    &limits(),
                ),
                Err(ForgeError::InvalidConfig { .. })
            ),
            "a row group larger than the file forces a roll per row group"
        );
        assert!(
            matches!(
                ForgeTablePolicy::extract(
                    &metadata_with(vec![(FILE_TARGET_PROPERTY, &u64::MAX.to_string())]),
                    &limits(),
                ),
                Err(ForgeError::InvalidConfig { .. })
            ),
            "a target whose oversized ceiling overflows is refused before planning"
        );
        assert!(
            matches!(
                ForgeTablePolicy::extract(
                    &metadata_with(vec![(crate::catalog::TABLE_VERSION_PROPERTY, "v1")]),
                    &limits(),
                ),
                Err(ForgeError::InvalidConfig { .. })
            ),
            "outputs cannot name a definition the table does not declare canonically"
        );
    }

    /// The policy selects the version the definition declares, and its outputs
    /// land under that version's decimal path segment.
    ///
    /// # Panics
    ///
    /// Panics when the policy selects another version or another location.
    #[test]
    fn forge_table_policy_selects_the_declared_version_path() {
        let policy = ForgeTablePolicy::extract(
            &metadata_with(vec![(
                crate::catalog::TABLE_VERSION_PROPERTY,
                "9007199254740993",
            )]),
            &limits(),
        )
        .expect("a canonical version is admissible");
        assert_eq!(policy.table_version.get(), 9_007_199_254_740_993);
        assert_eq!(
            policy.data_location,
            "file:///warehouse/tenant/table/data/forge/9007199254740993"
        );
    }

    /// The small-file threshold is 75% of the table's resolved file target.
    ///
    /// At the 2 GiB deployment default that is 1.5 GiB (1536 MiB), which
    /// selects a 512 MiB staged file and never a merged output that reached
    /// the target. A declared target moves the threshold with it.
    ///
    /// # Panics
    /// Panics when a default or declared target derives the wrong threshold.
    #[test]
    fn small_file_threshold_is_three_quarters_of_the_resolved_target() {
        let defaulted =
            ForgeTablePolicy::extract(&metadata_with(Vec::new()), &ForgeConfig::default())
                .expect("default geometry is admissible");
        assert_eq!(defaulted.target_file_size_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(defaulted.small_file_threshold_bytes, 1536 * 1024 * 1024);

        let declared = ForgeTablePolicy::extract(
            &metadata_with(vec![(FILE_TARGET_PROPERTY, "268435456")]),
            &ForgeConfig::default(),
        )
        .expect("declared geometry is admissible");
        assert_eq!(declared.small_file_threshold_bytes, 201_326_592);

        let odd = ForgeTablePolicy::extract(
            &metadata_with(vec![(FILE_TARGET_PROPERTY, "134217731")]),
            &ForgeConfig::default(),
        )
        .expect("an odd declared target is admissible");
        assert_eq!(
            odd.small_file_threshold_bytes, 100_663_298,
            "the threshold is the floor of 75% of the declared target"
        );
    }

    /// Only `SmallFiles` keeps a lone small file waiting for a partner.
    ///
    /// The group filter requires two files per group, so a single staged
    /// file in a partition is not rewritten into an identical copy of
    /// itself. `Full`, `FilesWithDelete`, and both of `Auto`'s strategies keep
    /// the upstream configuration with no group filter.
    ///
    /// # Panics
    /// Panics when a task type carries the wrong group filter.
    #[test]
    fn only_small_files_requires_a_partner_file() {
        let policy = ForgeTablePolicy::extract(&metadata_with(Vec::new()), &ForgeConfig::default())
            .expect("default geometry is admissible");
        let ForgeTaskPlanning::Explicit(CompactionPlanningConfig::SmallFiles(small)) =
            policy.planning(ForgeCompactionType::SmallFiles, false)
        else {
            panic!("small-files planning is explicit");
        };
        assert_eq!(
            small.group_filters,
            Some(GroupFilters {
                min_group_file_count: Some(2),
                ..GroupFilters::default()
            })
        );
        let ForgeTaskPlanning::Explicit(CompactionPlanningConfig::Full(_)) =
            policy.planning(ForgeCompactionType::Full, false)
        else {
            panic!("full planning is explicit and has no group filter term");
        };
        let ForgeTaskPlanning::Explicit(CompactionPlanningConfig::FilesWithDeletes(deletes)) =
            policy.planning(ForgeCompactionType::FilesWithDelete, false)
        else {
            panic!("files-with-delete planning is explicit");
        };
        assert_eq!(deletes.group_filters, None);
        let ForgeTaskPlanning::Auto {
            files_with_deletes,
            small_files,
        } = policy.planning(ForgeCompactionType::Auto, false)
        else {
            panic!("auto planning chooses between upstream strategies");
        };
        assert_eq!(files_with_deletes.group_filters, None);
        assert_eq!(small_files.group_filters, None);
    }

    /// Auto gates on table-wide counts and tries delete-heavy work first, as
    /// upstream `74bdc45` does, rather than the fork's union selector.
    ///
    /// # Panics
    /// Panics when the one-file guard, either count floor, or the
    /// delete-first order departs from upstream.
    #[test]
    fn auto_candidates_follow_upstream_thresholds_and_delete_first_order() {
        assert!(
            auto_candidates(1, 1, 1).is_empty(),
            "one file plans nothing"
        );
        assert!(
            auto_candidates(4, 4, 0).is_empty(),
            "four small files stay below the floor"
        );
        assert_eq!(auto_candidates(5, 5, 0), vec![UpstreamSmallFiles]);
        assert_eq!(auto_candidates(2, 0, 1), vec![UpstreamFilesWithDeletes]);
        assert_eq!(
            auto_candidates(6, 5, 1),
            vec![UpstreamFilesWithDeletes, UpstreamSmallFiles],
            "delete-heavy work is tried before small files"
        );
    }

    /// Builds `file_count` unpartitioned scan tasks whose sizes sum exactly to
    /// `total_bytes`, suitable for exercising `iceberg-compaction-core`'s
    /// parallelism calculator directly.
    fn synthetic_scan_tasks(
        metadata: &TableMetadata,
        file_count: usize,
        total_bytes: u64,
    ) -> Vec<iceberg::scan::FileScanTask> {
        let base_size = total_bytes / (file_count as u64);
        let remainder = total_bytes % (file_count as u64);
        let schema = Arc::clone(metadata.current_schema());
        (0..file_count)
            .map(|idx| {
                let length = base_size + u64::from((idx as u64) < remainder);
                iceberg::scan::FileScanTask {
                    file_size_in_bytes: length,
                    start: 0,
                    length,
                    record_count: None,
                    first_row_id: None,
                    data_sequence_number: Some(1),
                    data_file_path: format!(
                        "file:///warehouse/tenant/table/data/forge/1/file-{idx:04}.vortex"
                    ),
                    data_file_format: iceberg::spec::DataFileFormat::Vortex,
                    schema: Arc::clone(&schema),
                    project_field_ids: Vec::new(),
                    predicate: None,
                    deletes: Vec::new(),
                    sequence_number: 1,
                    file_sequence_number: Some(1),
                    partition: None,
                    partition_spec: None,
                    name_mapping: None,
                    unified_partition_type: None,
                    case_sensitive: true,
                    key_metadata: None,
                }
            })
            .collect()
    }

    /// Two-level dynamic sizing scales `BinPack` groups with pod vCPUs
    /// (`(effective_cpu / 2).clamp(1, 8)`: 8 on 16-vCPU, 2 on 4-vCPU, 1 on
    /// 1-vCPU) and preserves the worker queue admission invariant when a
    /// worker has a narrower budget.
    ///
    /// # Panics
    ///
    /// Panics when `iceberg-compaction-core` produces a different parallelism
    /// than expected for any pod size or when a bounded plan is refused by the
    /// worker admission queue.
    #[test]
    fn dynamic_parallelism_scales_binpack_groups_and_respects_worker_admission() {
        use crate::forge::managed::queue::{
            ForgeCompactionQueue, ForgePlanAdmission, ForgePushResult,
        };

        const SIXTEEN_GIB: u64 = 16 * 1024 * 1024 * 1024;
        let metadata = metadata_with(Vec::new());
        let tasks = synthetic_scan_tasks(&metadata, 100, SIXTEEN_GIB);

        // Zero per-plan parallelism is refused at policy extraction.
        assert!(matches!(
            ForgeTablePolicy::extract(
                &metadata,
                &ForgeConfig {
                    max_plan_parallelism: 0,
                    ..ForgeConfig::default()
                },
            ),
            Err(ForgeError::InvalidConfig { .. })
        ));

        for (effective_cpu, expected_parallelism) in [(16_usize, 16_usize), (4, 4), (1, 1)] {
            let max_plan_parallelism = ForgeConfig::default_max_plan_parallelism(effective_cpu);
            let worker_max_parallelism = u32::try_from(effective_cpu)
                .expect("worker parallelism fits u32")
                .max(1);
            let pending_budget = u32::try_from(effective_cpu.saturating_mul(16).max(64))
                .expect("pending budget fits u32")
                .max(worker_max_parallelism);
            let config = ForgeConfig {
                max_plan_parallelism,
                ..ForgeConfig::default()
            };
            let policy = ForgeTablePolicy::extract(&metadata, &config)
                .expect("pod geometry is admissible")
                .with_max_plan_parallelism(worker_max_parallelism as usize);

            for compaction_type in [ForgeCompactionType::SmallFiles, ForgeCompactionType::Full] {
                let ForgeTaskPlanning::Explicit(planning_config) =
                    policy.planning(compaction_type, false)
                else {
                    panic!("{compaction_type:?} planning must be explicit");
                };
                let groups = FileSelector::group_tasks_with_strategy(
                    tasks.clone(),
                    PlanStrategy::from(&planning_config),
                    &planning_config,
                )
                .expect("100-file / 16 GiB BinPack grouping succeeds");
                assert!(
                    groups.len() >= 8,
                    "16 GiB at 2 GiB BinPack target must split into ~8 groups, got {}",
                    groups.len()
                );
                let mut queue = ForgeCompactionQueue::new(worker_max_parallelism, pending_budget);
                for (plan_index, group) in groups.into_iter().enumerate() {
                    let group_bytes: u64 = group.data_files.iter().map(|t| t.length).sum();
                    let plan = CompactionPlan::new(group, "main".to_owned(), 1);
                    if group_bytes >= policy.target_file_size_bytes * 7 / 8 {
                        let expected_for_group =
                            expected_parallelism.min(plan.file_group.data_files.len());
                        assert_eq!(
                            plan.recommended_executor_parallelism(),
                            expected_for_group,
                            "{compaction_type:?} full BinPack group on {effective_cpu}-vCPU pod must recommend {expected_for_group}"
                        );
                    }
                    assert!(
                        plan.recommended_executor_parallelism() <= expected_parallelism,
                        "no group may exceed per-plan cap {expected_parallelism}"
                    );
                    let required = u32::try_from(plan.recommended_executor_parallelism())
                        .expect("parallelism fits u32");
                    assert_eq!(
                        queue.push(
                            ForgePlanAdmission {
                                task_id: uuid::Uuid::nil(),
                                plan_index,
                                required_parallelism: required,
                            },
                            None,
                        ),
                        ForgePushResult::Added,
                        "planned group must always fit the worker admission queue"
                    );
                }
            }
        }

        // Admission invariant: even when ForgeConfig allows 8, a worker with a
        // narrower max_task_parallelism (1, 3, or 4) caps planning so the queue
        // never rejects the plan as RejectedTooLarge.
        let wide_config = ForgeConfig {
            max_plan_parallelism: 8,
            ..ForgeConfig::default()
        };
        for worker_max in [1_u32, 3, 4] {
            let policy = ForgeTablePolicy::extract(&metadata, &wide_config)
                .expect("wide geometry is admissible")
                .with_max_plan_parallelism(worker_max as usize);
            let ForgeTaskPlanning::Explicit(planning_config) =
                policy.planning(ForgeCompactionType::SmallFiles, false)
            else {
                panic!("small-files planning is explicit");
            };
            let groups = FileSelector::group_tasks_with_strategy(
                tasks.clone(),
                PlanStrategy::from(&planning_config),
                &planning_config,
            )
            .expect("bounded grouping succeeds");
            let plan = CompactionPlan::new(
                groups.into_iter().next().expect("at least one group"),
                "main".to_owned(),
                1,
            );
            assert_eq!(
                plan.recommended_executor_parallelism(),
                worker_max as usize,
                "worker cap {worker_max} must bound planned parallelism"
            );
            let mut queue = ForgeCompactionQueue::new(worker_max, worker_max);
            assert_eq!(
                queue.push(
                    ForgePlanAdmission {
                        task_id: uuid::Uuid::nil(),
                        plan_index: 0,
                        required_parallelism: u32::try_from(
                            plan.recommended_executor_parallelism()
                        )
                        .expect("fits u32"),
                    },
                    None,
                ),
                ForgePushResult::Added,
                "worker-bounded plan must never be RejectedTooLarge"
            );
        }
    }

    /// `BinPack` packs a 13 GiB / 228-file partition into ~7 target-sized plans
    /// (~2 GiB each, at most 1 remainder group), and on a 16-vCPU pod
    /// (`max_task_parallelism = 16`, `max_plan_parallelism = 8`) each ~2 GiB
    /// plan requests `recommended_executor_parallelism() = 8` so
    /// [`ForgeCompactionQueue`] admits at most 2 concurrent plans
    /// (`2 × 8 = 16`) while holding the remaining plans in pending.
    ///
    /// # Panics
    ///
    /// Panics when `BinPack` group counts, per-plan parallelism, or queue
    /// admission bounds deviate from the production 16-vCPU sizing invariants.
    #[test]
    fn binpack_13_gib_partition_and_16_vcpu_queue_admits_at_most_two_concurrent_plans() {
        use crate::forge::managed::queue::{
            ForgeCompactionQueue, ForgePlanAdmission, ForgePushResult,
        };

        const THIRTEEN_GIB: u64 = 13 * 1024 * 1024 * 1024;
        const TWO_GIB: u64 = 2 * 1024 * 1024 * 1024;

        let metadata = metadata_with(Vec::new());
        let tasks = synthetic_scan_tasks(&metadata, 228, THIRTEEN_GIB);

        let effective_cpu = 16_usize;
        let max_plan_parallelism = ForgeConfig::default_max_plan_parallelism(effective_cpu);
        assert_eq!(max_plan_parallelism, 16);

        let worker_max_parallelism = 16_u32;
        let pending_budget = u32::try_from((effective_cpu * 16).max(64)).expect("fits u32");
        assert_eq!(pending_budget, 256);

        let config = ForgeConfig {
            max_plan_parallelism,
            ..ForgeConfig::default()
        };
        let policy = ForgeTablePolicy::extract(&metadata, &config)
            .expect("16-vCPU geometry is admissible")
            .with_max_plan_parallelism(worker_max_parallelism as usize);
        assert_eq!(policy.target_file_size_bytes, TWO_GIB);
        assert_eq!(policy.min_size_per_partition(), TWO_GIB / 16);

        let ForgeTaskPlanning::Explicit(planning_config) =
            policy.planning(ForgeCompactionType::SmallFiles, false)
        else {
            panic!("small-files planning must be explicit");
        };
        let groups = FileSelector::group_tasks_with_strategy(
            tasks,
            PlanStrategy::from(&planning_config),
            &planning_config,
        )
        .expect("13 GiB / 228-file BinPack grouping succeeds");

        assert!(
            (6..=8).contains(&groups.len()),
            "13 GiB at 2 GiB BinPack target should form ~7 plans, got {}",
            groups.len()
        );
        let remainder_groups = groups
            .iter()
            .filter(|g| g.data_files.iter().map(|t| t.length).sum::<u64>() < TWO_GIB * 7 / 8)
            .count();
        assert!(
            remainder_groups <= 1,
            "at most 1 remainder group expected, got {remainder_groups}"
        );

        let mut queue = ForgeCompactionQueue::new(worker_max_parallelism, pending_budget);
        let plans: Vec<CompactionPlan> = groups
            .into_iter()
            .map(|group| CompactionPlan::new(group, "main".to_owned(), 1))
            .collect();

        for (plan_index, plan) in plans.iter().enumerate() {
            let group_bytes: u64 = plan.file_group.data_files.iter().map(|t| t.length).sum();
            if group_bytes >= TWO_GIB * 7 / 8 {
                assert_eq!(
                    plan.recommended_executor_parallelism(),
                    16,
                    "each ~2 GiB BinPack plan must request 16 cores on a 16-vCPU pod"
                );
            }
            assert_eq!(
                queue.push(
                    ForgePlanAdmission {
                        task_id: uuid::Uuid::nil(),
                        plan_index,
                        required_parallelism: u32::try_from(
                            plan.recommended_executor_parallelism()
                        )
                        .expect("fits u32"),
                    },
                    None,
                ),
                ForgePushResult::Added,
                "every BinPack plan must fit in the pending queue"
            );
        }

        let mut admitted = 0_usize;
        while queue.pop().is_some() {
            admitted += 1;
        }
        assert_eq!(
            admitted, 1,
            "16-vCPU queue with 16-core plans must admit 1 concurrent plan"
        );
        assert_eq!(queue.running_parallelism_sum(), 16);
        assert_eq!(queue.waiting_plan_count(), plans.len() - 1);
    }

    /// Copy-on-write `Full` planning across multiple physical partitions and
    /// partition specs selects every eligible file exactly once while keeping
    /// each emitted `BinPack` group strictly within a single physical
    /// `(spec_id, partition)` identity.
    ///
    /// # Panics
    ///
    /// Panics when any eligible file is omitted or duplicated, or when a
    /// planned group mixes files from different partitions or partition specs.
    #[test]
    fn cow_full_planning_selects_all_files_once_and_preserves_partition_and_spec_boundaries() {
        use std::collections::HashSet;

        use iceberg::spec::{
            Literal, NestedField, PartitionSpec, PrimitiveType, Schema, Struct, Transform, Type,
            UnboundPartitionSpec,
        };

        let schema = Arc::new(
            Schema::builder()
                .with_schema_id(0)
                .with_fields(vec![
                    Arc::new(NestedField::required(
                        1,
                        "ts",
                        Type::Primitive(PrimitiveType::Timestamp),
                    )),
                    Arc::new(NestedField::required(
                        2,
                        "part",
                        Type::Primitive(PrimitiveType::String),
                    )),
                    Arc::new(NestedField::required(
                        3,
                        "region",
                        Type::Primitive(PrimitiveType::String),
                    )),
                ])
                .build()
                .expect("schema"),
        );

        let spec_0: Arc<PartitionSpec> = Arc::new(
            UnboundPartitionSpec::builder()
                .with_spec_id(0)
                .add_partition_field(2, "part", Transform::Identity)
                .expect("spec 0 field")
                .build()
                .bind(Arc::clone(&schema))
                .expect("bind spec 0"),
        );
        let spec_1: Arc<PartitionSpec> = Arc::new(
            UnboundPartitionSpec::builder()
                .with_spec_id(1)
                .add_partition_field(2, "part", Transform::Identity)
                .expect("spec 1 part")
                .add_partition_field(3, "region", Transform::Identity)
                .expect("spec 1 region")
                .build()
                .bind(Arc::clone(&schema))
                .expect("bind spec 1"),
        );

        let make_task = |idx: usize,
                         length: u64,
                         spec: &Arc<PartitionSpec>,
                         partition: Struct|
         -> iceberg::scan::FileScanTask {
            iceberg::scan::FileScanTask {
                file_size_in_bytes: length,
                start: 0,
                length,
                record_count: None,
                first_row_id: None,
                data_sequence_number: Some(1),
                data_file_path: format!(
                    "file:///warehouse/tenant/table/data/forge/1/cow-{idx:04}.vortex"
                ),
                data_file_format: iceberg::spec::DataFileFormat::Vortex,
                schema: Arc::clone(&schema),
                project_field_ids: Vec::new(),
                predicate: None,
                deletes: Vec::new(),
                sequence_number: 1,
                file_sequence_number: Some(1),
                partition: Some(partition),
                partition_spec: Some(Arc::clone(spec)),
                name_mapping: None,
                unified_partition_type: None,
                case_sensitive: true,
                key_metadata: None,
            }
        };

        // Small files across two specs and four distinct physical partitions
        // (well below 2 GiB target so Table-scoped BinPack would merge them).
        let file_size = 64 * 1024 * 1024;
        let p_a = Struct::from_iter([Some(Literal::string("a"))]);
        let p_b = Struct::from_iter([Some(Literal::string("b"))]);
        let p_a_us = Struct::from_iter([Some(Literal::string("a")), Some(Literal::string("us"))]);
        let p_a_eu = Struct::from_iter([Some(Literal::string("a")), Some(Literal::string("eu"))]);

        let tasks = vec![
            make_task(0, file_size, &spec_0, p_a.clone()),
            make_task(1, file_size, &spec_0, p_a.clone()),
            make_task(2, file_size, &spec_0, p_b.clone()),
            make_task(3, file_size, &spec_1, p_a_us.clone()),
            make_task(4, file_size, &spec_1, p_a_us.clone()),
            make_task(5, file_size, &spec_1, p_a_eu.clone()),
        ];
        let expected_paths: HashSet<String> =
            tasks.iter().map(|t| t.data_file_path.clone()).collect();

        let metadata = metadata_with(Vec::new());
        let policy = ForgeTablePolicy::extract(&metadata, &limits())
            .expect("default geometry is admissible");
        let ForgeTaskPlanning::Explicit(planning_config) =
            policy.planning(ForgeCompactionType::Auto, true)
        else {
            panic!("copy-on-write planning must be explicit Full");
        };

        let groups = FileSelector::group_tasks_with_strategy(
            tasks,
            PlanStrategy::from(&planning_config),
            &planning_config,
        )
        .expect("CoW multi-partition BinPack grouping succeeds");

        assert_eq!(
            groups.len(),
            4,
            "4 distinct (spec_id, partition) identities must form 4 separate groups"
        );

        let mut seen_paths = HashSet::new();
        for group in &groups {
            assert!(
                !group.data_files.is_empty(),
                "emitted group must not be empty"
            );
            let first = &group.data_files[0];
            let expected_spec_id = first
                .partition_spec
                .as_ref()
                .expect("spec present")
                .spec_id();
            let expected_partition = first.partition.as_ref().expect("partition present");

            for file in &group.data_files {
                assert!(
                    seen_paths.insert(file.data_file_path.clone()),
                    "file {} was selected more than once",
                    file.data_file_path
                );
                let spec_id = file
                    .partition_spec
                    .as_ref()
                    .expect("spec present")
                    .spec_id();
                let partition = file.partition.as_ref().expect("partition present");
                assert_eq!(
                    spec_id, expected_spec_id,
                    "group crossed partition spec boundary"
                );
                assert_eq!(
                    partition, expected_partition,
                    "group crossed physical partition boundary"
                );
            }
        }
        assert_eq!(
            seen_paths, expected_paths,
            "every eligible file must be selected exactly once"
        );
    }
}
