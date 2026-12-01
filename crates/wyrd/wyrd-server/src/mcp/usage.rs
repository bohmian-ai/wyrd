//! Tenant usage over MCP.
//!
//! A typed projection of the same [`UsageReports`] read HTTP serves. It is
//! advertised to every caller and authorizes and audits `usage:read` when
//! called.

use rmcp::model::{CallToolResult, Tool};
use serde_json::{Map as JsonMap, Value as JsonValue};
use wyrd_spec::error::WyrdError;
use wyrd_spec::usage::{UsageQuery, UsageReport};

use super::principals::{parse_args, tool};
use super::{WyrdMcpHandler, structured};
use crate::components::auth::Caller;
use crate::components::usage::service::UsageReports;

/// Wire name of the usage read.
pub(super) const READ: &str = "usage.read";

/// The read tool every authenticated caller may be shown.
#[must_use]
pub(super) fn descriptors() -> Vec<Tool> {
    vec![tool::<UsageQuery, UsageReport>(
        READ,
        "Read tenant usage",
        "Read this tenant's accepted ingress: exact logical bytes, rows and objects per UTC \
         hour or day and source, counted once when Wyrd accepted them. from and to are RFC \
         3339 instants, widened to whole buckets; granularity is hour (at most 31 days) or day \
         (default, at most 400 days). The report carries the meter version, accounting start, \
         earliest retained hour, freshness (last projection, pending summaries and the oldest \
         one), provisional, true while the totals may still grow, and storage: the compressed \
         bytes the tenant's data occupies now, measured apart from ingress and independent of \
         the range. A range of exactly one UTC calendar month with operator pricing in effect \
         at its start carries estimate: the pinned pricing revision, currency, and base, \
         ingress, storage and total charges as exact decimal strings; a charge whose usage is \
         not completely measured is null, and so is the total. Requires usage:read.",
        true,
    )]
}

impl WyrdMcpHandler {
    /// Run the usage read for `caller`.
    ///
    /// # Errors
    /// Returns a Wyrd error when the arguments do not match [`UsageQuery`] or
    /// the [`UsageReports`] read refuses or fails.
    pub(super) async fn mcp_usage(
        &self,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let query: UsageQuery = parse_args(Some(arguments.unwrap_or_default()), READ)?;
        structured(&UsageReports::new(&self.state).read(&caller, query).await?)
    }
}
