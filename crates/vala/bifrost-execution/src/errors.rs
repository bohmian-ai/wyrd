//! Typed execution failures that keep their identity across the Oracle
//! boundary and across distributed peers.
//!
//! Physical operators raise these; Oracle classifies them when it maps a
//! `DataFusion` failure into the stable public catalog. Both sides name the
//! same types, so execution never depends on Oracle to raise them.

use std::error::Error;
use std::fmt::{self, Display, Formatter};

use datafusion::error::DataFusionError;
use wyrd_spec::vala::error::BifrostError;

use crate::storage::error_chain_contains_not_found;

/// A catalogued [`BifrostError`] raised inside query execution.
///
/// Distributed execution forwards an external error between peers as its
/// `Display` text only, so this envelope renders the error's tagged serde
/// form. Every execution site that fails with a catalogued error raises it
/// through [`Self::external`], and [`Self::find`] reads it back on the
/// coordinator, so a worker failure keeps the same code and details as a
/// local one. Locally the typed error also stays reachable as `source`.
#[derive(Debug)]
pub struct QueryCatalogError(BifrostError);

impl QueryCatalogError {
    /// Wraps `error` in the envelope, for a caller that boxes it into a
    /// non-`DataFusion` external error such as a Parquet one.
    #[must_use]
    pub const fn new(error: BifrostError) -> Self {
        Self(error)
    }

    /// Wraps `error` as the external `DataFusion` error execution raises.
    pub fn external(error: BifrostError) -> DataFusionError {
        DataFusionError::External(Box::new(Self(error)))
    }

    /// Returns the catalogued error `error` carries, if any.
    ///
    /// Walks the source chain: a local chain holds the typed error, while a
    /// worker's failure arrives with its innermost error reduced to text,
    /// which is this envelope's tagged serde form whether the worker raised
    /// it as a `DataFusion` or a Parquet external error. Any other leaf text,
    /// malformed or not, carries no catalog identity.
    pub fn find(error: &(dyn Error + 'static)) -> Option<BifrostError> {
        let mut source = Some(error);
        while let Some(current) = source {
            if let Some(found) = current.downcast_ref::<BifrostError>() {
                return Some(found.clone());
            }
            source = current.source();
            if source.is_none() {
                return serde_json::from_str::<BifrostError>(&current.to_string()).ok();
            }
        }
        None
    }
}

impl Display for QueryCatalogError {
    /// Writes the error's tagged serde form, the text peers forward.
    ///
    /// # Errors
    ///
    /// Returns [`fmt::Error`] when the formatter fails or the error does not
    /// serialize, which its plain string and integer fields never cause.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let tagged = serde_json::to_string(&self.0).map_err(|_| fmt::Error)?;
        formatter.write_str(&tagged)
    }
}

impl Error for QueryCatalogError {
    /// Exposes the typed error so a local caller can downcast it directly.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

/// Domain marker for one authenticated warehouse object lost after cut
/// selection, raised by Iceberg file planning or by the Parquet read.
#[derive(Debug, thiserror::Error)]
#[error("authenticated Iceberg object disappeared after cut selection")]
pub struct OracleIcebergStaleObject {
    /// Exact typed storage cause retained for diagnostics and downcast proof.
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync>,
}

/// Detects the footer tenant refusal anywhere in an execution error chain.
///
/// Oracle's footer tenant proof fails a scan with
/// [`BifrostError::QueryTenantInvariant`] the moment an opened object's footer
/// is missing or names a foreign tenant. That refusal is a security outcome, not a
/// transport failure, so every layer that classifies a stream error must
/// recognize it here rather than collapsing it into a retryable class and
/// losing the reason the query was refused.
pub fn is_tenant_invariant_error(error: &DataFusionError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(source) = current {
        if matches!(
            source.downcast_ref::<BifrostError>(),
            Some(BifrostError::QueryTenantInvariant)
        ) {
            return true;
        }
        current = source.source();
    }
    false
}

/// Detects only the marker emitted by authenticated Iceberg object access.
pub fn is_stale_iceberg_object_error(error: &DataFusionError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(source) = current {
        if source.downcast_ref::<OracleIcebergStaleObject>().is_some() {
            return true;
        }
        current = source.source();
    }
    false
}

/// Marks a Vortex read failure caused by a vanished object as stale, as
/// Oracle marks a vanished Parquet object.
pub fn mark_vortex_stale(error: vortex::error::VortexError) -> vortex::error::VortexError {
    if error_chain_contains_not_found(&error) {
        vortex::error::VortexError::external(OracleIcebergStaleObject {
            source: Box::new(error),
        })
    } else {
        error
    }
}
