//! Redux catalog error taxonomy.

use std::sync::Arc;

use thiserror::Error;

/// Failures produced by the Redux-owned Bifrost catalog.
#[derive(Debug, Error)]
pub enum BifrostCatalogError {
    /// Iceberg catalog or metadata operation failed.
    #[error("iceberg catalog error: {0}")]
    Iceberg(#[from] iceberg::Error),
    /// Tenant-scoped Vala catalog query failed.
    #[error("catalog SQL error: {0}")]
    Sql(#[from] vala_sql::SqlError),
    /// A user field attempted to use a server-owned column name.
    #[error("reserved system column: {0}")]
    ReservedColumn(String),
    /// The tenant-scoped logical table registration does not exist.
    #[error("bifrost table not found: {0}")]
    TableNotFound(String),
    /// The supplied schema does not match the tenant-scoped registration.
    #[error("schema fingerprint mismatch for table: {0}")]
    FingerprintMismatch(String),
    /// A registration declaration — physical layout or compaction file
    /// target — was rejected, or a valid declaration conflicted with the
    /// table's existing registration.
    ///
    /// The variant carries the already-public error so the exact field,
    /// violation, and column survive to the HTTP, MCP, and SDK boundaries
    /// unchanged.
    #[error("registration declaration rejected: {0}")]
    Registration(wyrd_spec::vala::BifrostError),
    /// Durable catalog metadata is internally inconsistent.
    #[error("catalog metadata inconsistency: {0}")]
    MetadataMismatch(String),
    /// Iceberg changed around every attempted tenant manifest projection.
    #[error("catalog visibility cut did not stabilize after {attempts} attempts")]
    UnstableCut {
        /// Number of complete snapshot/SQL/snapshot attempts discarded.
        attempts: u8,
    },
    /// A prepared row cannot be placed safely in either snapshot or hot membership.
    #[error("catalog publication visibility is ambiguous")]
    AmbiguousPublication,
    /// The physical tenant/table binding is invalid.
    #[error("invalid tenant table binding: {0}")]
    InvalidBinding(String),
    /// `DataFusion` provider construction failed.
    #[error("datafusion provider error: {0}")]
    DataFusion(#[from] datafusion::error::DataFusionError),
    /// A catalog read shared by concurrent callers failed; each of them
    /// reports the one failure.
    #[error(transparent)]
    Shared(Arc<BifrostCatalogError>),
}

impl BifrostCatalogError {
    /// Returns the failure one caller of a shared read reports.
    ///
    /// The last holder takes the original. Any other caller gets a copy, or
    /// [`Self::Shared`] for a variant whose source cannot be copied, so
    /// `Shared` only ever wraps one of those.
    pub(crate) fn from_shared(error: Arc<Self>) -> Self {
        Arc::try_unwrap(error).unwrap_or_else(|error| match &*error {
            Self::ReservedColumn(column) => Self::ReservedColumn(column.clone()),
            Self::TableNotFound(table) => Self::TableNotFound(table.clone()),
            Self::FingerprintMismatch(table) => Self::FingerprintMismatch(table.clone()),
            Self::Registration(error) => Self::Registration(error.clone()),
            Self::MetadataMismatch(detail) => Self::MetadataMismatch(detail.clone()),
            Self::UnstableCut { attempts } => Self::UnstableCut {
                attempts: *attempts,
            },
            Self::AmbiguousPublication => Self::AmbiguousPublication,
            Self::InvalidBinding(detail) => Self::InvalidBinding(detail.clone()),
            Self::Iceberg(_) | Self::Sql(_) | Self::DataFusion(_) | Self::Shared(_) => {
                Self::Shared(error)
            }
        })
    }

    /// Reports whether this failure is an object-store `NotFound`.
    ///
    /// Oracle reacquires its active cut once when the exact metadata document
    /// an acquisition selected has already been removed by a catalog move;
    /// `object_store`'s typed `NotFound` is the only evidence of that, and it
    /// survives as a source of the Iceberg error.
    #[must_use]
    pub fn is_missing_object(&self) -> bool {
        match self {
            Self::Iceberg(error) => crate::storage::error_chain_contains_not_found(error),
            Self::Shared(error) => error.is_missing_object(),
            _ => false,
        }
    }

    /// Convert the engine-local error into the stable public Bifrost catalog.
    #[must_use]
    pub fn into_public(self) -> wyrd_spec::vala::BifrostError {
        use wyrd_spec::vala::BifrostError as PublicError;

        match self {
            Self::ReservedColumn(column) => PublicError::ReservedColumn { column },
            Self::TableNotFound(table) => PublicError::TableNotFound { table },
            Self::FingerprintMismatch(table) => PublicError::FingerprintMismatch { table },
            Self::Registration(error) => error,
            Self::MetadataMismatch(detail) | Self::InvalidBinding(detail) => {
                PublicError::MetadataMismatch { detail }
            }
            Self::UnstableCut { .. } | Self::AmbiguousPublication => {
                PublicError::QueryVisibilityUnavailable
            }
            error @ (Self::DataFusion(_) | Self::Iceberg(_) | Self::Sql(_) | Self::Shared(_)) => {
                error.unreachable()
            }
        }
    }

    /// Logs a failure whose source stays private and returns its public form;
    /// a shared failure maps exactly as the one it wraps.
    fn unreachable(&self) -> wyrd_spec::vala::BifrostError {
        let detail = match self {
            Self::Shared(error) => return error.unreachable(),
            Self::DataFusion(_) => "query provider construction failed",
            Self::Sql(_) => "catalog database operation failed",
            _ => "catalog metadata operation failed",
        };
        tracing::error!(error = %self, "Redux {detail}");
        wyrd_spec::vala::BifrostError::CatalogUnreachable {
            detail: detail.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every caller of a failed shared read reports the same public error as
    /// a caller that read alone, and a variant callers match on stays itself.
    #[test]
    fn shared_failures_keep_their_meaning() {
        let missing = Arc::new(BifrostCatalogError::TableNotFound("t".to_owned()));
        assert!(matches!(
            BifrostCatalogError::from_shared(Arc::clone(&missing)),
            BifrostCatalogError::TableNotFound(table) if table == "t"
        ));
        for (failure, expected) in [
            (
                BifrostCatalogError::Sql(vala_sql::SqlError::NoRows),
                "catalog database operation failed",
            ),
            (
                BifrostCatalogError::Iceberg(iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    "unreadable",
                )),
                "catalog metadata operation failed",
            ),
        ] {
            let held = Arc::new(failure);
            let shared = BifrostCatalogError::from_shared(Arc::clone(&held)).into_public();
            let last = BifrostCatalogError::from_shared(held).into_public();
            assert_eq!(shared, last);
            assert!(matches!(
                shared,
                wyrd_spec::vala::BifrostError::CatalogUnreachable { detail }
                    if detail == expected
            ));
        }
        let ambiguous = Arc::new(BifrostCatalogError::AmbiguousPublication);
        assert!(matches!(
            BifrostCatalogError::from_shared(Arc::clone(&ambiguous)).into_public(),
            wyrd_spec::vala::BifrostError::QueryVisibilityUnavailable
        ));
    }

    /// Ambiguous publication metadata fails as visibility unavailable.
    #[test]
    fn ambiguous_publication_maps_to_visibility_unavailable() {
        assert!(matches!(
            BifrostCatalogError::AmbiguousPublication.into_public(),
            wyrd_spec::vala::BifrostError::QueryVisibilityUnavailable
        ));
    }
}
