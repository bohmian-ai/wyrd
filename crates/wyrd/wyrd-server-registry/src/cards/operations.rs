//! Reusable concrete Cards service operations and authorization helpers
//! shared by HTTP routes, storage, verification, platform, and MCP adapters.
//!
//! Kept independent of Axum route registration so consumers never depend on
//! HTTP handlers.

use wyrd_runtime::Permission;
use wyrd_runtime::permission::{Action, CardPermissionScope, PermissionScope, Resource};
use wyrd_server_auth::{Caller, audit};
use wyrd_server_foundation::registry_db_error;
use wyrd_spec::envelope::{Card, CardKind};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::{GetCardResponse, ListCardsRequest, ListCardsResponse};
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_sql::queries::cards::card_scopes;

use crate::cards::service::{self, CardFiles, conceal_absence, no_visible_card, require_object};
use crate::state::RegistryState;

/// Authorize, audit, and read one Card by its exact kind-qualified UID.
///
/// Shared by HTTP and the MCP `cards.get` tool so both audit `cards:read`
/// standalone and refuse a UID outside the requested kind identically.
///
/// # Errors
/// Returns [`WyrdError::PermissionDeniedRbac`] without `cards:read`,
/// [`WyrdError::RegistryCardNotFound`], with the one detail of
/// [`no_visible_card`], when the UID is absent, hidden, or of another kind,
/// and the other registry errors of [`service::get_card_by_uid`].
pub async fn get_card_for(
    state: &RegistryState,
    caller: &Caller,
    kind: &CardKind,
    card_uid: &CardUid,
) -> Result<GetCardResponse, WyrdError> {
    let objects =
        authorize_card_objects(state, caller, "card.read.uid", &format!("card:{card_uid}"))?;
    let response = service::get_card_by_uid(state, caller, card_uid)
        .await
        .map_err(conceal_absence)?;
    require_visible(objects.as_deref(), &response.card)?;
    if &response.card.kind != kind {
        return Err(no_visible_card());
    }
    Ok(response)
}

/// Authorize, audit, and read one Card by its exact identity.
///
/// Shared by HTTP and MCP so both audit `cards:read` under the same
/// exact-reference resource. A reference that also names a UID must name the
/// UID of the Card at that identity.
///
/// # Errors
/// Returns the errors of [`get_card_objects_by_ref_for`].
pub async fn get_card_by_ref_for(
    state: &RegistryState,
    caller: &Caller,
    card_ref: &CardRef,
) -> Result<GetCardResponse, WyrdError> {
    get_card_objects_by_ref_for(state, caller, card_ref)
        .await
        .map(|(response, _)| response)
}

/// [`get_card_by_ref_for`], also returning the completed files its hydration
/// verified, for a reader of the Card's files.
///
/// # Errors
/// Returns the errors of [`authorize_card_ref`],
/// [`WyrdError::RegistryCardNotFound`], with the one detail of
/// [`no_visible_card`], when the Card is absent or hidden or the named UID is
/// another Card's, and the other errors of
/// [`service::get_card_objects_by_ref`].
pub async fn get_card_objects_by_ref_for(
    state: &RegistryState,
    caller: &Caller,
    card_ref: &CardRef,
) -> Result<(GetCardResponse, CardFiles), WyrdError> {
    let objects = authorize_card_ref(state, caller, card_ref)?;
    let (response, files) = service::get_card_objects_by_ref(state, caller, card_ref)
        .await
        .map_err(conceal_absence)?;
    require_visible(objects.as_deref(), &response.card)?;
    if let Some(uid) = &card_ref.uid
        && response.card.metadata.uid.as_ref() != Some(uid)
    {
        return Err(no_visible_card());
    }
    Ok((response, files))
}

/// Authorize and audit the caller's `cards:read` of one exact Card reference,
/// returning the Card objects of [`authorize_card_objects`] for the read to
/// apply through [`require_visible`].
///
/// # Errors
/// Returns [`WyrdError::PermissionDeniedRbac`] without `cards:read` at any
/// scope.
pub fn authorize_card_ref(
    state: &RegistryState,
    caller: &Caller,
    card_ref: &CardRef,
) -> Result<Option<Vec<CardPermissionScope>>, WyrdError> {
    authorize_card_objects(state, caller, "card.read.ref", &card_resource(card_ref))
}

/// Authorize, audit, and list Cards for HTTP and MCP through the same
/// operation.
///
/// # Errors
/// Returns a permission denial or the registry's filter, cursor, and storage
/// errors.
pub async fn list_cards_for(
    state: &RegistryState,
    caller: &Caller,
    request: ListCardsRequest,
) -> Result<ListCardsResponse, WyrdError> {
    let objects = authorize_card_objects(state, caller, "card.read.list", "cards")?;
    service::list_cards(state, caller, request, objects).await
}

/// Render one exact Card reference as a stable audit resource string.
#[must_use]
pub fn card_resource(card_ref: &CardRef) -> String {
    format!(
        "card:{}/{}@{}",
        card_ref.kind.wire_name(),
        card_ref.name,
        card_ref.version,
    )
}

/// Evaluate and audit `required` on one Card family or exact version.
///
/// # Errors
/// Returns the public permission error when no grant covers `required` at
/// `scope`.
pub fn authorize_card_at(
    state: &RegistryState,
    caller: &Caller,
    required: &Permission,
    operation: &str,
    resource: &str,
    scope: CardPermissionScope,
) -> Result<(), WyrdError> {
    let anywhere = caller
        .principal
        .effective_permissions
        .covers_operation(&required.resource, &required.action);
    let required = if anywhere {
        required.at(PermissionScope::Card(scope))
    } else {
        required.clone()
    };
    state.authorize(caller, &required, operation, resource)
}

/// Evaluate and audit `required` on the registered Card `card_uid`, at the
/// exact scope the registry records for it, retained tombstones included.
///
/// # Errors
/// Returns the public permission error without a covering grant,
/// `WYRD_REGISTRY_404_CARD_NOT_FOUND` when the UID names no Card of the
/// tenant, and registry errors.
pub async fn authorize_card_uid(
    state: &RegistryState,
    caller: &Caller,
    required: &Permission,
    operation: &str,
    card_uid: &CardUid,
) -> Result<(), WyrdError> {
    let resource = format!("card:{card_uid}");
    if !caller
        .principal
        .effective_permissions
        .covers_operation(&required.resource, &required.action)
    {
        return state.authorize(caller, required, operation, &resource);
    }
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let scope = card_scopes(&mut conn, std::slice::from_ref(card_uid))
        .await?
        .remove(card_uid);
    conn.commit().await.map_err(registry_db_error)?;
    let scope = scope.ok_or_else(|| {
        WyrdError::registry_card_not_found(format!("card {card_uid} was not found"))
    })?;
    authorize_card_at(state, caller, required, operation, &resource, scope)
}

/// Authorize and audit `cards:read` for `operation` on `resource`, returning
/// the Card objects the read reaches: `None` for every Card, otherwise the
/// caller's granted families and exact versions, which the read applies
/// before building any result.
///
/// # Errors
/// Returns [`WyrdError::PermissionDeniedRbac`] without `cards:read` at any
/// scope.
pub fn authorize_card_objects(
    state: &RegistryState,
    caller: &Caller,
    operation: &str,
    resource: &str,
) -> Result<Option<Vec<CardPermissionScope>>, WyrdError> {
    let objects = caller
        .principal
        .effective_permissions
        .card_objects(&Resource::Cards, &Action::Read);
    match objects {
        Some(objects) if !objects.is_empty() => {
            let allowed = audit::audit_event(
                caller,
                operation,
                resource,
                &Permission::card_read().to_string(),
                AuditOutcome::Allowed,
            );
            state
                .bifrost
                .scribe_outbox()
                .stage(caller.data_tenant_id, allowed);
            Ok(Some(objects))
        }
        objects => state
            .authorize(caller, &Permission::card_read(), operation, resource)
            .map(|()| objects),
    }
}

/// Refuse `card` as not found when it is outside a scoped reader's
/// `objects`, so an inaccessible Card and an unknown one look the same.
///
/// # Errors
/// Returns the errors of [`require_object`].
pub fn require_visible(
    objects: Option<&[CardPermissionScope]>,
    card: &Card,
) -> Result<(), WyrdError> {
    let required = match &card.metadata.uid {
        Some(uid) => {
            CardPermissionScope::version(card.kind.clone(), card.metadata.name.clone(), uid.clone())
        }
        None => CardPermissionScope::family(card.kind.clone(), card.metadata.name.clone()),
    };
    require_object(objects, &required)
}
