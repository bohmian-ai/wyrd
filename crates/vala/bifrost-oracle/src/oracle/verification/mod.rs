//! Reads of verification evidence kept as private histories and published
//! lifecycles.

use std::sync::Arc;

use wyrd_runtime::PrincipalKind;

use super::{AuthorizedQueryContext, BifrostError, Oracle};
use crate::catalog::TableRef;

mod rows;
mod sources;

pub use rows::{FrameRows, LifecycleRows};
pub(super) use sources::{PrivateTables, PublishedProvider, PublishedSource, is_private};

impl Oracle {
    /// Answers the four public verification sources from the published
    /// lifecycle and selected history of an isolated store.
    #[cfg(feature = "test-support")]
    pub fn publish_verification_sources_for_test(&self) {
        self.published_sources
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// The tables a statement naming `tables` pins for `context`.
    ///
    /// Only SYSTEM may name a private verification table. On a store whose
    /// public sources are answered from them, any other reader's statement
    /// pins both beside the sources it names.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryForbidden`] when any other principal
    /// names a private table.
    pub(super) fn pinned_tables(
        &self,
        context: &AuthorizedQueryContext,
        tables: Arc<Vec<TableRef>>,
    ) -> Result<Arc<Vec<TableRef>>, BifrostError> {
        if context.principal.kind == PrincipalKind::System {
            return Ok(tables);
        }
        if tables.iter().any(is_private) {
            tracing::warn!(
                request_id = %context.request_id,
                "Oracle refused a direct query over a private verification table"
            );
            return Err(BifrostError::QueryForbidden);
        }
        #[cfg(feature = "test-support")]
        if self
            .published_sources
            .load(std::sync::atomic::Ordering::Acquire)
            && tables
                .iter()
                .any(|table| PublishedSource::of(table).is_some())
        {
            let private = sources::private_tables();
            return Ok(Arc::new(tables.iter().cloned().chain(private).collect()));
        }
        Ok(tables)
    }
}
