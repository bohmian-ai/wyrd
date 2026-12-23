//! Forge output path generation and identity validation for Vortex
//! compaction rewrites.

use iceberg_compaction_core::CompactionError;
use iceberg_compaction_core::managed::OutputPathGenerator;
use uuid::Uuid;
use wyrd_spec::vala::ids::TableVersion;

use super::super::identity::ForgeOutputIdentity;

/// Generates and validates Forge output object paths matching
/// [`ForgeOutputIdentity`].
pub(super) struct ForgeVortexPathGenerator {
    /// Base Forge data location for this table version.
    data_location: String,
    /// Table Forge data root used to validate every output path.
    forge_root: String,
    /// Attempt identity embedded in every produced object path.
    attempt_id: Uuid,
    /// Target table version embedded in validated output identities.
    table_version: TableVersion,
    /// Plan-scoped writer UUID paired with the per-writer ordinal.
    writer_uuid: Uuid,
}

impl ForgeVortexPathGenerator {
    /// Creates a path generator bound to one Forge attempt and table version.
    pub(super) fn new(
        data_location: String,
        forge_root: String,
        attempt_id: Uuid,
        table_version: TableVersion,
        writer_uuid: Uuid,
    ) -> Self {
        Self {
            data_location,
            forge_root,
            attempt_id,
            table_version,
            writer_uuid,
        }
    }
}

impl OutputPathGenerator for ForgeVortexPathGenerator {
    fn next_output_path(
        &self,
        partition_path: Option<&str>,
        local_ordinal: u64,
    ) -> Result<String, CompactionError> {
        let output_path = build_output_path(
            &self.data_location,
            partition_path,
            self.attempt_id,
            local_ordinal,
            self.writer_uuid,
        );
        self.validate_output_path(&output_path)?;
        Ok(output_path)
    }

    fn validate_output_path(&self, path: &str) -> Result<(), CompactionError> {
        ForgeOutputIdentity::validate(path, &self.forge_root, self.attempt_id, self.table_version)
            .map(|_| ())
            .map_err(|error| CompactionError::External(Box::new(error)))
    }
}

/// Formats one Forge output object path matching [`ForgeOutputIdentity`].
fn build_output_path(
    data_location: &str,
    partition_path: Option<&str>,
    attempt_id: Uuid,
    ordinal: u64,
    writer_uuid: Uuid,
) -> String {
    let root = data_location.trim_end_matches('/');
    let file_name = format!("{attempt_id}-{ordinal:05}-{writer_uuid}.vortex");
    match partition_path {
        Some(part) if !part.is_empty() => format!("{root}/{part}/{file_name}"),
        _ => format!("{root}/{file_name}"),
    }
}
