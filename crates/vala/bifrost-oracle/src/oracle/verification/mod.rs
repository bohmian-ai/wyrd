//! Reads of verification evidence kept as private histories and published
//! lifecycles.

use std::sync::Arc;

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
        self.planner
            .published_sources
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// The tables a statement naming `tables` pins for `context`.
    ///
    /// Only SYSTEM may read a private verification table. On a store whose
    /// public sources are answered from them, any other reader's statement
    /// pins both beside the sources it names. There a discovery read may also
    /// name `executions`, and gets the current published version of each.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryForbidden`] when any other statement
    /// names a private table.
    pub(super) fn pinned_tables(
        &self,
        context: &AuthorizedQueryContext,
        tables: Arc<Vec<TableRef>>,
    ) -> Result<Arc<Vec<TableRef>>, BifrostError> {
        if context.reads_private_tables() {
            return Ok(tables);
        }
        let published = self.planner.publishes_sources();
        let private = sources::private_tables();
        let discovers = |table: &TableRef| context.discovery && published && *table == private[0];
        if tables
            .iter()
            .any(|table| is_private(table) && !discovers(table))
        {
            tracing::warn!(
                request_id = %context.request_id,
                "Oracle refused a direct query over a private verification table"
            );
            return Err(BifrostError::QueryForbidden);
        }
        if published
            && tables
                .iter()
                .any(|table| PublishedSource::of(table).is_some())
        {
            let named = tables.iter().filter(|table| !is_private(table));
            return Ok(Arc::new(named.cloned().chain(private).collect()));
        }
        Ok(tables)
    }
}
