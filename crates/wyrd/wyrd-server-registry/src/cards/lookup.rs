//! Batch Card reads by exact identity, paged related Cards and the
//! Repository family listing.
//!
//! Each answers a whole page from one registry statement, so a panel showing
//! many related Cards, or the Repositories index, costs one request however
//! many rows it shows.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use base64::Engine;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use wyrd_runtime::Permission;
use wyrd_runtime::permission::CardPermissionScope;
use wyrd_semver::VersionBlock;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::{
    CardLookupItem, CardLookupRequest, CardLookupResponse, ListRepositoriesRequest,
    ListRepositoriesResponse, MAX_CARD_LOOKUP, MAX_LOOKUP_INBOUND, RELATED_PAGE,
    RelatedCardsRequest, RelatedCardsResponse, RelatedDirection, RepositoryEntry,
    RepositoryReadiness, RepositoryShow,
};
use wyrd_sql::queries::cards::{
    CardLookupRow, InboundSource, RelatedQuery, RepositoryListQuery, list_repositories,
    lookup_cards, related_cards,
};
use wyrd_sql::row_types::cards::CardSummaryRow;

use crate::cards::operations::{authorize_card_objects, card_resource};
use crate::cards::routes::{card_query, invalid_shape};
use crate::cards::service::summary_from_row;
use crate::state::RegistryState;
use wyrd_server_auth::Caller;
use wyrd_server_foundation::registry_db_error;
use wyrd_server_http::error::WyrdErrorResponse;

/// Default and largest Repository listing page.
const REPOSITORY_PAGE: u32 = 50;
/// Largest Repository listing page.
const MAX_REPOSITORY_PAGE: u32 = 200;

/// Read many Cards by exact identity in one request.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a body that does not match the
/// contract, `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE` for more than 1000
/// refs and UIDs, the permission errors of [`authorize_card_objects`], and
/// registry unavailability.
#[utoipa::path(
    post,
    path = "/cards/lookup",
    request_body = CardLookupRequest,
    responses(
        (status = 200, description = "The live, readable Cards matched", body = CardLookupResponse),
        (status = 400, description = "The body is not a lookup, or names more than 1000 Cards \
          (WYRD_SPEC_400_VALIDATION, WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not read Cards \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_AUTH_403_PRINCIPAL_ORPHANED)",
         body = WyrdProblem),
        (status = 503, description = "The registry is unavailable \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Cards"
)]
#[tracing::instrument(skip_all, fields(operation = "card.read.lookup"))]
pub(super) async fn lookup_cards_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<CardLookupRequest>, JsonRejection>,
) -> Result<Json<CardLookupResponse>, WyrdErrorResponse> {
    let request = match body {
        Ok(Json(request)) => request,
        Err(JsonRejection::JsonDataError(rejection)) => {
            return Err(invalid_shape("body", rejection.body_text()));
        }
        Err(rejection) => {
            return Err(WyrdErrorResponse::from(WyrdError::Validation {
                message: "card lookup body is not JSON".to_owned(),
                details: serde_json::json!({ "location": "body", "reason": rejection.body_text() }),
            }));
        }
    };
    Ok(Json(lookup_cards_for(&state, &caller, &request).await?))
}

/// Authorize, audit and run one Card lookup.
///
/// Every live Card a ref or UID names and the caller may read is returned
/// once; absent, deleted, failed, expired and hidden Cards are omitted, so a
/// scoped reader learns nothing of a Card outside its grants.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE` above
/// [`MAX_CARD_LOOKUP`] entries, the permission errors of
/// [`authorize_card_objects`], registry unavailability and the decode errors
/// of a stored row.
pub async fn lookup_cards_for(
    state: &RegistryState,
    caller: &Caller,
    request: &CardLookupRequest,
) -> Result<CardLookupResponse, WyrdError> {
    let named = request.refs.len() + request.uids.len();
    if named > MAX_CARD_LOOKUP as usize {
        return Err(WyrdError::registry_list_limit_out_of_range(
            u32::try_from(named).unwrap_or(u32::MAX),
            MAX_CARD_LOOKUP,
        ));
    }
    let objects = authorize_card_objects(state, caller, "card.read.lookup", "cards")?;
    if named == 0 {
        return Ok(CardLookupResponse { items: Vec::new() });
    }
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let rows = lookup_cards(
        &mut conn,
        &request.refs,
        &request.uids,
        request.include_inbound,
        objects.as_deref(),
    )
    .await?;
    conn.commit().await.map_err(registry_db_error)?;
    let items = rows
        .into_iter()
        .map(|row| lookup_item(row, request.include_spec))
        .collect::<Result<_, WyrdError>>()?;
    Ok(CardLookupResponse { items })
}

/// One looked-up or related Card as its wire item: its summary, its spec
/// when `include_spec`, and its first [`MAX_LOOKUP_INBOUND`] inbound sources
/// with `more_inbound` when the row read one past them.
///
/// # Errors
/// Returns the decode errors of a stored row or source.
fn lookup_item(row: CardLookupRow, include_spec: bool) -> Result<CardLookupItem, WyrdError> {
    let mut more_inbound = false;
    let inbound_refs = row
        .inbound
        .map(|sources| {
            let mut sources = sources.0;
            more_inbound = sources.len() > MAX_LOOKUP_INBOUND as usize;
            sources.truncate(MAX_LOOKUP_INBOUND as usize);
            sources.into_iter().map(source_ref).collect()
        })
        .transpose()?;
    Ok(CardLookupItem {
        card: summary_from_row(&CardSummaryRow::from(&row.card))?,
        spec: include_spec.then_some(row.card.spec),
        inbound_refs,
        more_inbound,
    })
}

/// Read one page of the Cards related to one exact Card.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a body that does not match the
/// contract, the errors of [`related_cards_for`], and registry
/// unavailability.
#[utoipa::path(
    post,
    path = "/cards/related",
    request_body = RelatedCardsRequest,
    responses(
        (status = 200, description = "One page of the live, readable related Cards",
         body = RelatedCardsResponse),
        (status = 400, description = "The body is not a related read, or its cursor is not \
          one (WYRD_SPEC_400_VALIDATION, WYRD_REGISTRY_400_INVALID_CARD_SPEC)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not read Cards \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_AUTH_403_PRINCIPAL_ORPHANED)",
         body = WyrdProblem),
        (status = 503, description = "The registry is unavailable \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Cards"
)]
#[tracing::instrument(skip_all, fields(operation = "card.read.related"))]
pub(super) async fn related_cards_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<RelatedCardsRequest>, JsonRejection>,
) -> Result<Json<RelatedCardsResponse>, WyrdErrorResponse> {
    let request = match body {
        Ok(Json(request)) => request,
        Err(JsonRejection::JsonDataError(rejection)) => {
            return Err(invalid_shape("body", rejection.body_text()));
        }
        Err(rejection) => {
            return Err(WyrdErrorResponse::from(WyrdError::Validation {
                message: "related Card body is not JSON".to_owned(),
                details: serde_json::json!({ "location": "body", "reason": rejection.body_text() }),
            }));
        }
    };
    Ok(Json(related_cards_for(&state, &caller, &request).await?))
}

/// The position a related-Card cursor continues after: the last row's kind,
/// name, version and UID.
#[derive(Serialize, Deserialize)]
struct RelatedCursor(InboundSource);

/// Authorize, audit and read one page of related Cards.
///
/// `cards:read` scopes the root and every related Card, and each related
/// Card's inbound sources, before the page is built, so a scoped reader
/// learns nothing of a Card outside its grants.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for an undecodable cursor,
/// the permission errors of [`authorize_card_objects`], registry
/// unavailability and the decode errors of a stored row.
pub async fn related_cards_for(
    state: &RegistryState,
    caller: &Caller,
    request: &RelatedCardsRequest,
) -> Result<RelatedCardsResponse, WyrdError> {
    let limit = RELATED_PAGE;
    let after = request
        .cursor
        .as_deref()
        .map(decode_cursor::<RelatedCursor>)
        .transpose()?
        .map(|cursor| cursor.0);
    let objects = authorize_card_objects(
        state,
        caller,
        "card.read.related",
        &card_resource(&request.card_ref),
    )?;
    let query = RelatedQuery {
        card: &request.card_ref,
        inbound: request.direction == RelatedDirection::Inbound,
        kinds: &request.kinds,
        with_inbound: request.include_inbound,
        after,
        limit,
        visible: objects.as_deref(),
    };
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let mut rows = related_cards(&mut conn, &query).await?;
    conn.commit().await.map_err(registry_db_error)?;
    let next_cursor = if rows.len() > limit as usize {
        rows.truncate(limit as usize);
        rows.last()
            .map(|last| {
                encode_cursor(&RelatedCursor((
                    last.card.kind.clone(),
                    last.card.name.clone(),
                    last.card.version.clone(),
                    last.card.card_uid,
                )))
            })
            .transpose()?
    } else {
        None
    };
    let items = rows
        .into_iter()
        .map(|row| lookup_item(row, request.include_spec))
        .collect::<Result<_, WyrdError>>()?;
    Ok(RelatedCardsResponse { items, next_cursor })
}

/// One stored inbound source as a UID-bearing ref.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when the stored kind, name,
/// version or UID no longer decodes.
fn source_ref(
    (kind, name, version, uid): (String, String, String, uuid::Uuid),
) -> Result<CardRef, WyrdError> {
    let invalid = |what: &str| {
        WyrdError::registry_invalid_card_spec(format!(
            "stored relationship source has invalid {what}"
        ))
    };
    Ok(CardRef {
        kind: CardKind::from_wire_name(&kind).ok_or_else(|| invalid("kind"))?,
        name: CardName::new(name).map_err(|_| invalid("name"))?,
        version: version
            .parse::<VersionBlock>()
            .map_err(|_| invalid("version"))?,
        uid: Some(CardUid::from_uuid(uid).map_err(WyrdError::from_card_uid_error)?),
    })
}

/// List the tenant's Repository Card families and reachable undeclared
/// repositories, one page per request.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for a malformed query,
/// `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`, an invalid cursor, the
/// permission errors of [`authorize_card_objects`], and registry
/// unavailability.
#[utoipa::path(
    get,
    path = "/cards/repositories",
    params(
        ("query" = Option<String>, Query, description = "Case-insensitive text matched \
          against the family name and `owner/name`"),
        ("show" = Option<RepositoryShow>, Query, description = "Readiness segment; default all"),
        ("repository_id" = Option<String>, Query, description = "Only the row for this \
          provider repository id"),
        ("reachable" = Option<bool>, Query, description = "Only repositories the GitHub \
          connection reaches"),
        ("limit" = Option<i32>, Query, description = "Page size, 1 to 200; default 50"),
        ("cursor" = Option<String>, Query, description = "Opaque `next_cursor` of the \
          previous page")
    ),
    responses(
        (status = 200, description = "One page of repositories", body = ListRepositoriesResponse),
        (status = 400, description = "The query, limit or cursor is invalid \
          (WYRD_SPEC_400_VALIDATION, WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE, \
          WYRD_REGISTRY_400_INVALID_CARD_SPEC)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not read Cards \
          (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_AUTH_403_PRINCIPAL_ORPHANED)",
         body = WyrdProblem),
        (status = 503, description = "The registry is unavailable \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)",
         body = WyrdProblem)
    ),
    tag = "Cards"
)]
#[tracing::instrument(skip_all, fields(operation = "card.read.repositories"))]
pub(super) async fn list_repositories_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<ListRepositoriesRequest>, QueryRejection>,
) -> Result<Json<ListRepositoriesResponse>, WyrdErrorResponse> {
    Ok(Json(
        list_repositories_for(&state, &caller, &card_query(query)?).await?,
    ))
}

/// The position a Repository listing cursor continues after.
#[derive(Serialize, Deserialize)]
struct RepositoryCursor {
    /// Whether the last row was an undeclared repository.
    undeclared: bool,
    /// The last row's family name or `owner/name`.
    key: String,
}

/// Authorize, audit and read one Repository listing page.
///
/// `cards:read` is required and scopes the families; undeclared repositories
/// are the GitHub connection's inventory, so they are listed only when the
/// caller also holds `github_connections:read`. That second decision is
/// audited and never refuses the listing.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE` outside `1..=200`,
/// `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for an undecodable cursor, the
/// permission errors of [`authorize_card_objects`], registry unavailability
/// and the decode errors of a stored row.
pub async fn list_repositories_for(
    state: &RegistryState,
    caller: &Caller,
    request: &ListRepositoriesRequest,
) -> Result<ListRepositoriesResponse, WyrdError> {
    let limit = match request.limit {
        None => REPOSITORY_PAGE,
        Some(value) => u32::try_from(value)
            .ok()
            .filter(|limit| (1..=MAX_REPOSITORY_PAGE).contains(limit))
            .ok_or_else(|| {
                WyrdError::registry_list_limit_out_of_range(
                    value.unsigned_abs(),
                    MAX_REPOSITORY_PAGE,
                )
            })?,
    };
    let after = request
        .cursor
        .as_deref()
        .map(decode_cursor::<RepositoryCursor>)
        .transpose()?
        .map(|cursor| (cursor.undeclared, cursor.key));
    let visible: Option<Vec<CardPermissionScope>> =
        authorize_card_objects(state, caller, "card.read.repositories", "cards")?;
    let undeclared = state
        .authorize(
            caller,
            &Permission::github_connections_read(),
            "card.read.repositories",
            "github_connection",
        )
        .is_ok();
    let readiness = match request.show.unwrap_or_default() {
        RepositoryShow::All => None,
        RepositoryShow::Ready => Some(vec!["ready"]),
        RepositoryShow::Inactive => Some(vec!["inactive", "none", "unselected"]),
        RepositoryShow::Undeclared => Some(vec!["undeclared"]),
    };
    let query = RepositoryListQuery {
        query: request.query.clone(),
        readiness,
        repository_id: request.repository_id.clone(),
        reachable: request.reachable,
        undeclared,
        after,
        limit,
        visible,
    };
    let mut conn = state.registry_tenant_conn(caller.data_tenant_id).await?;
    let page = list_repositories(&mut conn, &query).await?;
    conn.commit().await.map_err(registry_db_error)?;
    let (mut rows, total) = (page.rows, page.total);
    let next_cursor = if rows.len() > limit as usize {
        rows.truncate(limit as usize);
        rows.last()
            .map(|last| {
                encode_cursor(&RepositoryCursor {
                    undeclared: last.undeclared,
                    key: last.sort_key.clone(),
                })
            })
            .transpose()?
    } else {
        None
    };
    let items = rows
        .into_iter()
        .map(|row| {
            let version = |value: Option<String>| {
                value
                    .map(|value| value.parse::<VersionBlock>())
                    .transpose()
                    .map_err(|error| WyrdError::registry_invalid_version_block(error.to_string()))
            };
            Ok(RepositoryEntry {
                name: row
                    .name
                    .map(CardName::new)
                    .transpose()
                    .map_err(|error| WyrdError::registry_invalid_card_spec(error.to_string()))?,
                repository_id: row.repository_id,
                full_name: row.full_name,
                versions: row.versions,
                selected_version: version(row.selected_version)?,
                opens: version(row.opens)?,
                bindings: row.bindings,
                readiness: match row.readiness.as_str() {
                    "ready" => RepositoryReadiness::Ready,
                    "inactive" => RepositoryReadiness::Inactive,
                    "none" => RepositoryReadiness::None,
                    "unselected" => RepositoryReadiness::Unselected,
                    _ => RepositoryReadiness::Undeclared,
                },
            })
        })
        .collect::<Result<_, WyrdError>>()?;
    Ok(ListRepositoriesResponse {
        items,
        next_cursor,
        total,
        undeclared_included: undeclared,
    })
}

/// Decode a listing or related-Card cursor.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when it is not one.
fn decode_cursor<T: DeserializeOwned>(value: &str) -> Result<T, WyrdError> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| WyrdError::registry_invalid_card_spec("cursor is not valid base64"))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| WyrdError::registry_invalid_card_spec("cursor payload is invalid"))
}

/// Encode a listing or related-Card cursor.
///
/// # Errors
/// Returns an internal error when serialization fails.
fn encode_cursor<T: Serialize>(cursor: &T) -> Result<String, WyrdError> {
    let bytes = serde_json::to_vec(cursor)
        .map_err(|error| WyrdError::internal(format!("cursor serialization failed: {error}")))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}
