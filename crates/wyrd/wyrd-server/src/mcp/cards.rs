//! Card discovery and exact reads over MCP, sharing HTTP authorization and audit.

use axum::Json;
use axum::extract::{Path, State};
use rmcp::model::{CallToolResult, Tool};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};
use wyrd_runtime::permission::{Action, Resource};
use wyrd_spec::card::requirement::{RequirementManifest, RequirementSelection};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::protected::{
    ProtectedExecutionReceipt, ProtectedExecutionRequest, ProtectedExecutionResult,
    ProtectedVerifierSelection,
};
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::{
    CardLookupRequest, CardLookupResponse, GetCardResponse, ListCardsRequest, ListCardsResponse,
    ListRepositoriesRequest, ListRepositoriesResponse, RelatedCardsRequest, RelatedCardsResponse,
};
use wyrd_spec::verification::execution::{RequirementHistoryPage, RequirementHistoryRequest};

use super::principals::{parse_args, tool};
use super::{WyrdMcpHandler, structured};
use crate::components::auth::{AuthenticatedPrincipal, Caller};
use crate::components::cards::lookup::{
    list_repositories_for, lookup_cards_for, related_cards_for,
};
use crate::components::cards::routes::{get_card_by_ref_for, get_card_for, list_cards_for};
use crate::state::AppState;

/// Wire name of the one Card read, by exact reference or kind-qualified UID.
pub(super) const GET: &str = "cards.get";
/// Wire name of filtered Card discovery.
pub(super) const LIST: &str = "cards.list";
/// Wire name of the bounded batch read of exact Cards.
pub(super) const LOOKUP: &str = "cards.lookup";
/// Wire name of the paged read of one Card's related Cards.
pub(super) const RELATED: &str = "cards.related";
/// Wire name of the authorized requirement selection preview.
pub(super) const RESOLVE_REQUIREMENTS: &str = "cards.resolve_requirements";
/// Wire name of the permission scoped rule history query.
pub(super) const REQUIREMENT_HISTORY: &str = "cards.requirement_history";
/// Protected operations use the same authorization and audit as HTTP.
pub(super) const PROTECTED_PUBLISH: &str = "protected.publish";
/// Revoke a published protected verifier.
pub(super) const PROTECTED_REVOKE: &str = "protected.revoke";
/// Inspect a private verifier as an authorized inspector.
pub(super) const PROTECTED_INSPECT: &str = "protected.inspect";
/// Execute a published protected verifier.
pub(super) const PROTECTED_EXECUTE: &str = "protected.execute";
/// Read an approved protected execution projection.
pub(super) const PROTECTED_RESULT: &str = "protected.result";
/// Wire name of the joined Repository listing.
pub(super) const REPOSITORIES: &str = "cards.repositories";

/// One Card selector: an exact `card_ref` alone, or `kind` with `card_uid`.
///
/// Both forms are optional on the wire so the input schema stays one object;
/// [`Self::read`] accepts exactly one complete form and refuses any other
/// combination before authorization or IO.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetCardArgs {
    /// Exact versioned Card identity; use alone.
    #[serde(default)]
    pub(crate) card_ref: Option<CardRef>,
    /// Card kind namespace of `card_uid`; use with `card_uid`.
    #[serde(default)]
    pub(crate) kind: Option<CardKind>,
    /// Server-minted Card UID; use with `kind`.
    #[serde(default)]
    pub(crate) card_uid: Option<CardUid>,
}

/// Identify a public protected execution receipt.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProtectedResultArgs {
    /// Public execution identity.
    execution_id: ExecutionId,
}

/// Empty acknowledgement for publication changes.
#[derive(JsonSchema)]
struct ProtectedChangeResult {}

/// Describe protected mutations separately from reads for MCP discovery.
pub(crate) fn protected_write_descriptors() -> Vec<Tool> {
    vec![
        tool::<ProtectedVerifierSelection, ProtectedChangeResult>(
            PROTECTED_PUBLISH,
            "Publish protected Verifier",
            "Publish an operator configured binding. Requires an independently authorized publisher.",
            false,
        ),
        tool::<ProtectedVerifierSelection, ProtectedChangeResult>(
            PROTECTED_REVOKE,
            "Revoke protected Verifier",
            "Revoke a published binding. Requires an independently authorized publisher.",
            false,
        ),
        tool::<ProtectedExecutionRequest, ProtectedExecutionReceipt>(
            PROTECTED_EXECUTE,
            "Execute protected Verifier",
            "Execute a published Verifier with inline JSON and an independently authorized subject. Returns a receipt.",
            false,
        ),
    ]
}

/// Describe protected reads, each of which checks current authority.
pub(crate) fn protected_read_descriptors() -> Vec<Tool> {
    vec![
        tool::<ProtectedVerifierSelection, GetCardResponse>(
            PROTECTED_INSPECT,
            "Inspect protected Verifier",
            "Read the private root only as an independently authorized inspector.",
            true,
        ),
        tool::<ProtectedResultArgs, ProtectedExecutionResult>(
            PROTECTED_RESULT,
            "Read protected result",
            "Read an approved projection under current publication and subject grants.",
            true,
        ),
    ]
}

/// Coarse discovery only; each operation checks its exact authority again.
pub(super) fn may_change_protected(caller: &Caller) -> bool {
    let permissions = &caller.principal.effective_permissions;
    permissions.covers_operation(&Resource::Cards, &Action::Write)
        || permissions.covers_operation(&Resource::Verifier, &Action::Run)
}

/// Dispatches one validated selector to the shared audited read owners.
impl GetCardArgs {
    /// Read the selected Card through the HTTP read's authorization and audit.
    ///
    /// An exact `card_ref` goes to the reference read; `kind` with `card_uid`
    /// goes to the UID read. Any other combination is ambiguous or partial.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for an ambiguous or partial selector,
    /// then the read owner's permission, not-found, or registry errors.
    pub(crate) async fn read(
        self,
        state: &AppState,
        caller: &Caller,
    ) -> Result<GetCardResponse, WyrdError> {
        match (self.card_ref, self.kind, self.card_uid) {
            (Some(card_ref), None, None) => get_card_by_ref_for(state, caller, &card_ref).await,
            (None, Some(kind), Some(card_uid)) => {
                get_card_for(state, caller, &kind, &card_uid).await
            }
            _ => Err(WyrdError::Validation {
                message: format!(
                    "{GET} takes either card_ref alone or kind with card_uid, not both or part"
                ),
                details: serde_json::json!({ "tool": GET }),
            }),
        }
    }
}

/// Advertise the Card reads; each operation still enforces cards:read when called.
pub(crate) fn descriptors() -> Vec<Tool> {
    vec![
        tool::<GetCardArgs, GetCardResponse>(
            GET,
            "Read a Card",
            "Read one Card in this caller's tenant by an exact versioned card_ref, \
             or by kind with card_uid; pass exactly one form. card.status.verification \
             carries a Verifier's PSI/SPC baseline status and an owner Card's derived \
             binding_ids. card.relationships.outbound_refs holds the exact Cards it \
             references in each edge's ref field; follow them with cards.get by card_ref. \
             The Cards referencing it are paged by cards.related with direction inbound. \
             Requires cards:read.",
            true,
        ),
        tool::<ListCardsRequest, ListCardsResponse>(
            LIST,
            "List Cards",
            "Discover Cards in this caller's tenant by the existing filters. Returns metadata \
             summaries and an opaque next_cursor; choose an explicit version before reading. \
             No fuzzy search or automatic version selection. Requires cards:read.",
            true,
        ),
        tool::<CardLookupRequest, CardLookupResponse>(
            LOOKUP,
            "Look up Cards",
            "Read up to 1000 exact Cards in one call, by exact card_ref (kind, name, version) \
             and by card_uid. Returns each live, readable match once as a summary, with its \
             spec when include_spec and its first 50 readable inbound Card refs when \
             include_inbound (more_inbound when there are more; page them with cards.related). \
             A missing, deleted or unreadable Card is omitted, never an error. More than 1000 \
             refs and UIDs together is refused. Requires cards:read.",
            true,
        ),
        tool::<RelatedCardsRequest, RelatedCardsResponse>(
            RELATED,
            "List related Cards",
            "Page the live, readable Cards related to one exact card_ref: direction inbound \
             lists the Cards whose specs reference it, outbound the Cards it references. \
             Optional kinds filter; include_spec and include_inbound as in cards.lookup. Rows \
             are ordered by kind, name, version and UID, at most 50 per page; follow next_cursor unchanged for the next page. An absent or unreadable \
             card_ref yields an empty page. Requires cards:read.",
            true,
        ),
        tool::<RequirementSelection, RequirementManifest>(
            RESOLVE_REQUIREMENTS,
            "Resolve requirements",
            "Expand exact readable RequirementSet and Requirement references into a versioned manifest. \
             The server checks every pin and refuses the entire selection if any dependency is unavailable. \
             The preview is advisory; registration resolves the selection again.",
            true,
        ),
        tool::<RequirementHistoryRequest, RequirementHistoryPage>(
            REQUIREMENT_HISTORY,
            "Read requirement history",
            "Page actual invocations of one exact Requirement, optionally by subject. \
             Current Card and execution read grants filter the results before pagination.",
            true,
        ),
        tool::<ListRepositoriesRequest, ListRepositoriesResponse>(
            REPOSITORIES,
            "List Repositories",
            "List Repository Card families joined to the tenant's GitHub connection: each \
             family's version count, selected version, selected bindings and readiness, then \
             reachable repositories with no Card when the caller may read the connection \
             (undeclared_included). Filter by query text, show (ready, inactive, undeclared), \
             repository_id or reachable; total counts rows before filters. Follow next_cursor \
             unchanged for the next page. Requires cards:read.",
            true,
        ),
    ]
}

impl WyrdMcpHandler {
    /// Dispatch protected operations through the HTTP owners, including their
    /// independent operator checks and current tenant permissions.
    pub(super) async fn mcp_protected(
        &self,
        name: &str,
        caller: Caller,
        authenticated: AuthenticatedPrincipal,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, WyrdError> {
        use crate::components::protected;

        let state = State(self.state.clone());
        match name {
            PROTECTED_PUBLISH | PROTECTED_REVOKE | PROTECTED_INSPECT => {
                let selection: ProtectedVerifierSelection = parse_args(arguments, name)?;
                match name {
                    PROTECTED_PUBLISH => {
                        protected::publish(state, caller, authenticated, Json(selection)).await?;
                        structured(&serde_json::json!({}))
                    }
                    PROTECTED_REVOKE => {
                        protected::revoke(state, caller, authenticated, Json(selection)).await?;
                        structured(&serde_json::json!({}))
                    }
                    _ => structured(
                        &protected::inspect(state, caller, authenticated, Json(selection))
                            .await?
                            .0,
                    ),
                }
            }
            PROTECTED_EXECUTE => {
                let request: ProtectedExecutionRequest = parse_args(arguments, name)?;
                structured(
                    &protected::execute(state, caller, authenticated, None, Json(request))
                        .await?
                        .0,
                )
            }
            PROTECTED_RESULT => {
                let request: ProtectedResultArgs = parse_args(arguments, name)?;
                structured(
                    &protected::result(state, caller, Path(request.execution_id))
                        .await?
                        .0,
                )
            }
            _ => Err(WyrdError::Validation {
                message: "unknown protected operation".into(),
                details: serde_json::json!({}),
            }),
        }
    }

    /// Read indexed rule invocations under the caller's current grants.
    ///
    /// # Errors
    /// Returns invalid arguments, permission denials or registry errors.
    pub(super) async fn mcp_requirement_history(
        &self,
        caller: Caller,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, WyrdError> {
        let request = parse_args(Some(arguments.unwrap_or_default()), REQUIREMENT_HISTORY)?;
        structured(
            &crate::components::cards::requirements::history_for(&self.state, &caller, &request)
                .await?,
        )
    }
    /// Resolve a selection through the same authorized registry operation as HTTP.
    ///
    /// # Errors
    /// Returns invalid arguments, permission denials, or unavailable dependencies.
    pub(super) async fn mcp_resolve_requirements(
        &self,
        caller: Caller,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, WyrdError> {
        let selection = parse_args(Some(arguments.unwrap_or_default()), RESOLVE_REQUIREMENTS)?;
        structured(
            &crate::components::cards::requirements::resolve_for(&self.state, &caller, &selection)
                .await?,
        )
    }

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
        structured(&args.read(&self.state, &caller).await?)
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
        structured(&list_cards_for(&self.state, &caller, request).await?)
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
        structured(&lookup_cards_for(&self.state, &caller, &request).await?)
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
        structured(&related_cards_for(&self.state, &caller, &request).await?)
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
        structured(&list_repositories_for(&self.state, &caller, &request).await?)
    }
}
