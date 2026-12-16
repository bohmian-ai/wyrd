//! Tenant ingress accounting: the caller tenant's accepted logical bytes by
//! hour or day and source, with their freshness.
//!
//! The shared implementation every first-class SDK, the CLI, and MCP project.
//! It owns no state: the server authorizes `usage:read`, sums the tenant's
//! recorded deltas, and reports how current they are.

use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::Arc;

use reqwest::Method;

use crate::client::WyrdClient;

// The wire contract this handle speaks, re-exported so an SDK user reaches one
// module for the capability and its types.
pub use wyrd_spec::error::WyrdError;
pub use wyrd_spec::usage::{
    UsageBucket, UsageEstimate, UsageFreshness, UsageGranularity, UsageQuery, UsageReport,
    UsageSource, UsageSourceTotal, UsageStorage, UsageStoragePeriod,
};

/// Cheap-to-clone, tenant-scoped usage handle.
#[derive(Clone)]
pub struct Usage {
    /// Shared authenticated client owning transport and credentials.
    client: Arc<WyrdClient>,
}

impl Debug for Usage {
    /// Prints the handle without its client, which holds credential material.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("Usage").finish_non_exhaustive()
    }
}

impl Usage {
    /// Connect the handle through the ambient client, as
    /// [`WyrdClient::from_global`] resolves it.
    ///
    /// # Errors
    /// Returns a Wyrd error when no credential can be resolved or a required
    /// exchange is refused or unreachable.
    pub async fn connect() -> Result<Self, WyrdError> {
        Ok(Self {
            client: Arc::new(WyrdClient::connect_ambient().await?),
        })
    }

    /// Connect the handle as `client`'s principal, used as given.
    ///
    /// # Errors
    /// Returns the server's stable error when the client's required exchange
    /// is refused or unreachable.
    pub async fn connect_with(client: &WyrdClient) -> Result<Self, WyrdError> {
        Ok(Self {
            client: Arc::new(client.connected().await?),
        })
    }

    /// Read the caller tenant's accepted ingress over `query`'s range.
    ///
    /// # Arguments
    /// * `query` - The half-open UTC range and bucket granularity; the server
    ///   widens it to whole buckets.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` for an empty, reversed, or over-long
    /// range, `WYRD_PERMISSION_403_DENIED_RBAC` without `usage:read`,
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when accounting cannot be
    /// read, or the transport's error.
    pub async fn read(&self, query: &UsageQuery) -> Result<UsageReport, WyrdError> {
        let encoded =
            serde_urlencoded::to_string(query).map_err(|error| WyrdError::Validation {
                message: format!("usage query does not encode: {error}"),
                details: serde_json::json!({ "location": "query" }),
            })?;
        self.client
            .http
            .request_json::<(), _>(Method::GET, &format!("/v1/usage?{encoded}"), None)
            .await
    }
}
