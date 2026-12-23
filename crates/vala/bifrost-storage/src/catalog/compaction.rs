//! Registration-time compaction terms a Bifrost table stores in its Iceberg
//! properties.
//!
//! The catalog validates and persists these at registration and reports them
//! in a table description; Forge reads the same terms back from the loaded
//! table when it plans. One owner keeps the property key, the type spelling,
//! and the registrable file-target rule identical on both sides.

use std::collections::HashMap;

use iceberg::spec::{TableMetadata, TableProperties};
use wyrd_spec::vala::api::CompactionTypeWire;

use crate::catalog::error::BifrostCatalogError;

/// Physical compaction type a worker plans with.
pub const COMPACTION_TYPE_PROPERTY: &str = "wyrd.forge.compaction.type";

/// Deployment-wide rewrite file target for tables that declare none: 2 GiB.
///
/// Replaces Iceberg's 512 MiB writer default so every Bifrost table, built-in
/// or registered, compacts toward the same soft target unless its own
/// `write.target-file-size-bytes` property says otherwise.
pub const DEFAULT_TARGET_FILE_SIZE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Default encoded row-group target when the table declares none.
///
/// The same soft 128 MiB target Scribe's staged writer uses, so a table's row
/// groups keep one shape from staging through compaction.
pub const ROW_GROUP_TARGET_DEFAULT: u64 =
    crate::parquet::writer_properties::BIFROST_ROW_GROUP_TARGET_BYTES as u64;

/// Multiplier the managed core applies to derive its oversized ceiling.
///
/// Registration refuses a target whose ceiling would overflow *before* the
/// managed core is constructed, which is the difference between a refusal an
/// operator can read and a failure deep inside planning.
pub const OVERSIZED_CEILING_PERCENT: u64 = 180;

/// Reports whether `bytes` is a file target a table may declare at registration.
///
/// Registration cannot see a worker's operator limits, so it checks only what
/// holds under every deployment: the target is representable on this platform,
/// its oversized ceiling does not overflow, and it is at least the default
/// row-group target a newly registered table writes with. The small-file
/// threshold is a share of the target, so it sits below any admitted target.
/// Forge table policy extraction re-checks the full table and worker
/// combination at planning.
#[must_use]
pub fn registrable_target_file_size_bytes(bytes: u64) -> bool {
    bytes >= ROW_GROUP_TARGET_DEFAULT
        && bytes.checked_mul(OVERSIZED_CEILING_PERCENT).is_some()
        && usize::try_from(bytes).is_ok()
}

/// Physical selection a worker applies to one dispatched compaction task.
///
/// The four values are `RisingWave`'s `CompactionType`. `RisingWave` defaults
/// to `Full`; Forge defaults to `SmallFiles`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ForgeCompactionType {
    /// Choose a delete-heavy or small-file plan from table-wide thresholds.
    Auto,
    /// Rewrite every live data file.
    Full,
    /// Rewrite only data files below the small-file threshold, in groups of at
    /// least two files per partition.
    #[default]
    SmallFiles,
    /// Rewrite only data files with associated delete files.
    FilesWithDelete,
}

impl ForgeCompactionType {
    /// Returns the property and wire spelling of this type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Full => "full",
            Self::SmallFiles => "small-files",
            Self::FilesWithDelete => "files-with-delete",
        }
    }

    /// Parses the property and wire spelling of a type.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownCompactionType`] for an unknown spelling.
    pub fn parse(raw: &str) -> Result<Self, UnknownCompactionType> {
        match raw {
            "auto" => Ok(Self::Auto),
            "full" => Ok(Self::Full),
            "small-files" => Ok(Self::SmallFiles),
            "files-with-delete" => Ok(Self::FilesWithDelete),
            other => Err(UnknownCompactionType(other.to_owned())),
        }
    }
}

impl From<CompactionTypeWire> for ForgeCompactionType {
    /// Maps a registration's wire type onto the type a worker plans with.
    fn from(wire: CompactionTypeWire) -> Self {
        match wire {
            CompactionTypeWire::Auto => Self::Auto,
            CompactionTypeWire::Full => Self::Full,
            CompactionTypeWire::SmallFiles => Self::SmallFiles,
            CompactionTypeWire::FilesWithDelete => Self::FilesWithDelete,
        }
    }
}

impl From<ForgeCompactionType> for CompactionTypeWire {
    /// Maps a stored type back onto the wire spelling a description reports.
    fn from(kind: ForgeCompactionType) -> Self {
        match kind {
            ForgeCompactionType::Auto => Self::Auto,
            ForgeCompactionType::Full => Self::Full,
            ForgeCompactionType::SmallFiles => Self::SmallFiles,
            ForgeCompactionType::FilesWithDelete => Self::FilesWithDelete,
        }
    }
}

/// A stored or declared compaction type spelling no [`ForgeCompactionType`]
/// carries.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown Forge compaction type {0:?}")]
pub struct UnknownCompactionType(pub String);

/// Iceberg property naming a table's explicit Forge compaction file target.
pub(crate) const TARGET_FILE_SIZE_PROPERTY: &str =
    TableProperties::PROPERTY_WRITE_TARGET_FILE_SIZE_BYTES;

/// Reads the compaction file target a physical table's definition stores.
///
/// Creation always stores one, declared or resolved from the deployment
/// default; `None` only for metadata that stores none.
///
/// # Errors
/// Returns [`BifrostCatalogError::MetadataMismatch`] when the stored property
/// is not a base-ten byte count.
pub(crate) fn explicit_compaction_target(
    metadata: &TableMetadata,
) -> Result<Option<u64>, BifrostCatalogError> {
    metadata
        .properties()
        .get(TARGET_FILE_SIZE_PROPERTY)
        .map(|raw| {
            raw.parse::<u64>().map_err(|error| {
                BifrostCatalogError::MetadataMismatch(format!(
                    "stored {TARGET_FILE_SIZE_PROPERTY}={raw:?} is not a byte count: {error}"
                ))
            })
        })
        .transpose()
}

/// Reads the explicit compaction type a physical table stores.
///
/// `None` means the table declares none and Forge plans its `small-files` default.
///
/// # Errors
/// Returns [`BifrostCatalogError::MetadataMismatch`] when the stored property
/// is not a known compaction type spelling.
pub(crate) fn explicit_compaction_type(
    metadata: &TableMetadata,
) -> Result<Option<ForgeCompactionType>, BifrostCatalogError> {
    metadata
        .properties()
        .get(COMPACTION_TYPE_PROPERTY)
        .map(|raw| {
            ForgeCompactionType::parse(raw).map_err(|error| {
                BifrostCatalogError::MetadataMismatch(format!(
                    "stored {COMPACTION_TYPE_PROPERTY}={raw:?} is invalid: invalid Forge configuration: {error}"
                ))
            })
        })
        .transpose()
}

/// The Forge compaction options one dataset registration declares.
///
/// Every option is optional and independent: a declared option becomes the
/// new table's Iceberg property in its create transaction, and on a
/// re-registration must equal the stored value. An omitted file target is
/// stored as the deployment default resolved at creation; an omitted type
/// stores nothing and plans `small-files`. Omission never conflicts on
/// re-registration. [`Default`] declares nothing, which is how built-ins
/// register.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactionRegistration {
    /// Soft file target Forge compacts toward, stored as
    /// `write.target-file-size-bytes`.
    pub target_file_size_bytes: Option<u64>,
    /// Physical compaction type a worker plans with, stored as
    /// `wyrd.forge.compaction.type`.
    pub compaction_type: Option<ForgeCompactionType>,
}

impl CompactionRegistration {
    /// Rejects a declaration Forge could never honor, before any durable write.
    ///
    /// Only the file target has intrinsic shape: it must be registrable under
    /// Forge's file-size policy. Every compaction type is valid on its own.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Registration`] carrying
    /// `InvalidCompactionTarget` when the declared target is not registrable.
    pub(crate) fn validate(&self, fqn: &str) -> Result<(), BifrostCatalogError> {
        match self.target_file_size_bytes {
            Some(bytes) if !registrable_target_file_size_bytes(bytes) => {
                Err(BifrostCatalogError::Registration(
                    wyrd_spec::vala::BifrostError::InvalidCompactionTarget {
                        table: fqn.to_owned(),
                        bytes,
                    },
                ))
            }
            _ => Ok(()),
        }
    }

    /// Checks a re-registration's declared options against the stored table.
    ///
    /// Omission always matches and leaves the stored property untouched; a
    /// declared option must equal the table's explicit value, so declaring
    /// one for a table that stores none is a conflict. The target is checked
    /// before the type.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::Registration`] carrying
    /// `CompactionTargetMismatch` or `CompactionTypeMismatch` for a differing
    /// declaration, and a metadata mismatch when a stored property is
    /// malformed.
    pub(crate) fn assert_matches(
        &self,
        metadata: &TableMetadata,
        fqn: &str,
    ) -> Result<(), BifrostCatalogError> {
        if let Some(bytes) = self.target_file_size_bytes
            && explicit_compaction_target(metadata)? != Some(bytes)
        {
            return Err(BifrostCatalogError::Registration(
                wyrd_spec::vala::BifrostError::CompactionTargetMismatch {
                    table: fqn.to_owned(),
                },
            ));
        }
        if let Some(kind) = self.compaction_type
            && explicit_compaction_type(metadata)? != Some(kind)
        {
            return Err(BifrostCatalogError::Registration(
                wyrd_spec::vala::BifrostError::CompactionTypeMismatch {
                    table: fqn.to_owned(),
                },
            ));
        }
        Ok(())
    }

    /// Adds the options to a new table's creation properties.
    ///
    /// An omitted file target resolves to `default_target_file_size_bytes`;
    /// an omitted compaction type writes nothing.
    pub(crate) fn write_properties(
        &self,
        properties: &mut HashMap<String, String>,
        default_target_file_size_bytes: u64,
    ) {
        properties.insert(
            TARGET_FILE_SIZE_PROPERTY.to_owned(),
            self.target_file_size_bytes
                .unwrap_or(default_target_file_size_bytes)
                .to_string(),
        );
        if let Some(kind) = self.compaction_type {
            properties.insert(
                COMPACTION_TYPE_PROPERTY.to_owned(),
                kind.as_str().to_owned(),
            );
        }
    }
}
