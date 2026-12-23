//! Card discovery and exact reads over MCP, sharing canonical descriptors and
//! HTTP authorization/audit owned by [`wyrd_server_registry`].

use rmcp::model::CallToolResult;
use serde_json::{Map, Value};
use wyrd_server_auth::Caller;
use wyrd_server_http::mcp_schema::parse_args;
use wyrd_server_registry::cards::list_cards_for;
use wyrd_server_registry::cards::lookup::{
    list_repositories_for, lookup_cards_for, related_cards_for,
};
pub(crate) use wyrd_server_registry::mcp_tools::cards::{
    GET, GetCardArgs, LIST, LOOKUP, RELATED, REPOSITORIES, descriptors,
};
use wyrd_spec::error::WyrdError;

use crate::{WyrdMcpHandler, structured};

impl WyrdMcpHandler {
    /// Read one Card by either selector through the shared audited reads.
    ///
    /// # Errors
    /// Returns invalid or ambiguous arguments, permission denials, or registry
    /// read errors.
    pub(super) async fn mcp_get_card(
        &self,
        caller: Caller,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, WyrdError> {
        let args: GetCardArgs = parse_args(arguments, GET)?;
        structured(&args.read(&self.state.registry, &caller).await?)
    }

    /// Discover Cards through HTTP's authorization, audit, and list operation.
    ///
    /// # Errors
    /// Returns invalid arguments, permission denials, or registry list errors.
    pub(super) async fn mcp_list_cards(
        &self,
        caller: Caller,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, WyrdError> {
        let request = parse_args(Some(arguments.unwrap_or_default()), LIST)?;
        structured(&list_cards_for(&self.state.registry, &caller, request).await?)
    }

    /// Read a bounded batch of exact Cards through HTTP's authorization,
    /// audit, and lookup operation.
    ///
    /// # Errors
    /// Returns invalid arguments, an over-bound request, permission denials,
    /// or registry read errors.
    pub(super) async fn mcp_lookup_cards(
        &self,
        caller: Caller,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, WyrdError> {
        let request = parse_args(Some(arguments.unwrap_or_default()), LOOKUP)?;
        structured(&lookup_cards_for(&self.state.registry, &caller, &request).await?)
    }

    /// Read one page of related Cards through HTTP's authorization, audit,
    /// and related-Card operation.
    ///
    /// # Errors
    /// Returns invalid arguments or cursor, permission denials, or registry
    /// read errors.
    pub(super) async fn mcp_related_cards(
        &self,
        caller: Caller,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, WyrdError> {
        let request = parse_args(Some(arguments.unwrap_or_default()), RELATED)?;
        structured(&related_cards_for(&self.state.registry, &caller, &request).await?)
    }

    /// List Repository families and reachable repositories through HTTP's
    /// authorization, audit, and listing operation.
    ///
    /// # Errors
    /// Returns invalid arguments or cursor, an out-of-range limit, permission
    /// denials, or registry read errors.
    pub(super) async fn mcp_list_repositories(
        &self,
        caller: Caller,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, WyrdError> {
        let request = parse_args(Some(arguments.unwrap_or_default()), REPOSITORIES)?;
        structured(&list_repositories_for(&self.state.registry, &caller, &request).await?)
    }
}
