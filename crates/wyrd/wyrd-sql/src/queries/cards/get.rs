//! Lookup queries for single `wyrd.cards` rows.
#![deny(missing_docs)]

use wyrd_semver::VersionBlock;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardName, CardUid};

use crate::row_types::cards::{CardRow, ParsedCardRow};
use crate::tenant_conn::TenantConn;

/// The non-deleted Card rows at any of the given UIDs.
const SELECT_BY_UIDS: &str = r"
    SELECT card_uid, data_tenant_id, kind, name, version,
           spec, spec_hash, artifact_hash, labels, annotations,
           status, sub_principal_id, act_principal_id, created_at, updated_at, card_blob_uri
    FROM wyrd.cards
    WHERE card_uid = ANY($1) AND status != 'deleted'
";

/// The non-deleted Card row at one UID.
pub(super) const SELECT_BY_UID: &str = r"
    SELECT card_uid, data_tenant_id, kind, name, version,
           spec, spec_hash, artifact_hash, labels, annotations,
           status, sub_principal_id, act_principal_id, created_at, updated_at, card_blob_uri
    FROM wyrd.cards
    WHERE card_uid = $1 AND status != 'deleted'
";

/// The live Card row at one exact `kind`, `name` and `version`.
///
/// Live is the `cards_identity_unique` predicate, so the read is one probe of
/// that index and at most one row: a deleted, failed or expired row at the
/// identity is not the Card it names.
pub(super) const SELECT_BY_REF: &str = r"
    SELECT card_uid, data_tenant_id, kind, name, version,
           spec, spec_hash, artifact_hash, labels, annotations,
           status, sub_principal_id, act_principal_id, created_at, updated_at, card_blob_uri
    FROM wyrd.cards
    WHERE kind = $1 AND name = $2 AND version = $3
      AND status NOT IN ('deleted', 'failed', 'expired')
";

const SELECT_SCOPES: &str = r"
    SELECT card_uid, kind, name
    FROM wyrd.cards
    WHERE card_uid = ANY($1)
";

/// One registered Card's identity as an authorization check needs it.
#[derive(sqlx::FromRow)]
struct ScopeRow {
    /// The Card's UID.
    card_uid: uuid::Uuid,
    /// The stored Card kind.
    kind: String,
    /// The stored Card name.
    name: String,
}

const SELECT_FOR_RECONCILIATION: &str = r"
    SELECT card_uid, data_tenant_id, kind, name, version,
           spec, spec_hash, artifact_hash, labels, annotations,
           status, sub_principal_id, act_principal_id, created_at, updated_at, card_blob_uri
    FROM wyrd.cards
    WHERE card_uid = $1
";

/// Load one card by UID within the current tenant.
///
/// # Errors
/// Returns `WYRD_REGISTRY_404_CARD_NOT_FOUND` when no row matches.
/// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when stored data fails re-parse.
#[tracing::instrument(skip(conn), fields(tenant_id = %conn.data_tenant_id(), card_uid = %uid))]
pub async fn get_card_by_uid(
    conn: &mut TenantConn<'_>,
    uid: &CardUid,
) -> Result<ParsedCardRow, WyrdError> {
    let row = fetch_card_row(conn, uid)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "card registry lookup failed");
            WyrdError::registry_unavailable("card registry unavailable")
        })?
        .ok_or_else(|| WyrdError::registry_card_not_found(format!("no card with uid {uid}")))?;
    ParsedCardRow::try_from(row).map_err(|e| {
        WyrdError::registry_invalid_card_spec(format!("stored card failed to parse: {e}"))
    })
}

/// Load every non-deleted card matching any UID in `uids` within the current
/// tenant in one bounded SQL statement.
///
/// # Errors
/// Returns `WYRD_REGISTRY_503_UNAVAILABLE` when the query fails, or
/// `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when a stored row fails re-parse.
#[tracing::instrument(skip(conn, uids), fields(tenant_id = %conn.data_tenant_id(), count = uids.len()))]
pub async fn get_cards_by_uids(
    conn: &mut TenantConn<'_>,
    uids: &[CardUid],
) -> Result<Vec<ParsedCardRow>, WyrdError> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let raw_uids: Vec<uuid::Uuid> = uids.iter().map(CardUid::as_uuid).collect();
    let rows = sqlx::query_as::<_, CardRow>(SELECT_BY_UIDS)
        .bind(&raw_uids)
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "bulk card registry lookup failed");
            WyrdError::registry_unavailable("card registry unavailable")
        })?;
    rows.into_iter()
        .map(|row| {
            ParsedCardRow::try_from(row).map_err(|e| {
                WyrdError::registry_invalid_card_spec(format!("stored card failed to parse: {e}"))
            })
        })
        .collect()
}

/// Read one non-deleted Card row by UID within the current tenant, unparsed.
///
/// Callers that must tell a database failure, which aborts their
/// transaction, apart from an absent or unparseable Card use this and parse
/// with [`ParsedCardRow::try_from`]; [`get_card_by_uid`] folds both into
/// registry errors.
///
/// # Errors
/// Returns the database error when the read fails.
pub async fn fetch_card_row(
    conn: &mut TenantConn<'_>,
    uid: &CardUid,
) -> Result<Option<CardRow>, sqlx::Error> {
    sqlx::query_as::<_, CardRow>(SELECT_BY_UID)
        .bind(uid.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Load one Card including a retained deleted tombstone for reconciliation.
///
/// This is an internal lifecycle read. Public Card reads continue to exclude
/// deleted rows through [`get_card_by_uid`].
pub async fn get_card_for_reconciliation(
    conn: &mut TenantConn<'_>,
    uid: &CardUid,
) -> Result<ParsedCardRow, WyrdError> {
    let row = sqlx::query_as::<_, CardRow>(SELECT_FOR_RECONCILIATION)
        .bind(uid.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(|error| {
            tracing::error!(%error, %uid, "card reconciliation lookup failed");
            WyrdError::registry_unavailable("card registry unavailable")
        })?
        .ok_or_else(|| WyrdError::registry_card_not_found(format!("no card with uid {uid}")))?;
    ParsedCardRow::try_from(row).map_err(|error| {
        WyrdError::registry_invalid_card_spec(format!("stored card failed to parse: {error}"))
    })
}

/// Load the live card at its `(kind, name, version)` identity tuple.
///
/// A failed or expired row at the identity reads as not found here and stays
/// readable by UID through [`get_card_by_uid`].
///
/// # Errors
/// Same error surface as [`get_card_by_uid`].
#[tracing::instrument(
    skip(conn),
    fields(
        tenant_id = %conn.data_tenant_id(),
        kind = ?kind,
        name = %name,
        version = %version,
    ),
)]
pub async fn get_card_by_ref(
    conn: &mut TenantConn<'_>,
    kind: CardKind,
    name: &CardName,
    version: &VersionBlock,
) -> Result<ParsedCardRow, WyrdError> {
    let row = sqlx::query_as::<_, CardRow>(SELECT_BY_REF)
        .bind(kind.wire_name())
        .bind(name.as_str())
        .bind(version.as_str())
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "card registry lookup failed");
            WyrdError::registry_unavailable("card registry unavailable")
        })?
        .ok_or_else(|| {
            WyrdError::registry_card_not_found(format!(
                "no card {}/{} @ {}",
                kind.wire_name(),
                name,
                version,
            ))
        })?;
    ParsedCardRow::try_from(row).map_err(|e| {
        WyrdError::registry_invalid_card_spec(format!("stored card failed to parse: {e}"))
    })
}

/// Find a card by identity without turning an absent row into a public 404.
///
/// Identity is the tenant's flat `kind`, `name`, and `version`. `Ok(None)`
/// means no live row (not deleted, failed or expired) is visible at that
/// identity in the caller's tenant, which is distinct from a failed lookup;
/// a failed or expired row never blocks a redeclare of its version.
///
/// # Errors
/// Returns registry unavailability when the query fails, and
/// `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when the stored row no longer parses.
pub async fn find_card_by_ref(
    conn: &mut TenantConn<'_>,
    kind: CardKind,
    name: &CardName,
    version: &VersionBlock,
) -> Result<Option<ParsedCardRow>, WyrdError> {
    let row = sqlx::query_as::<_, CardRow>(SELECT_BY_REF)
        .bind(kind.wire_name())
        .bind(name.as_str())
        .bind(version.as_str())
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "card registry lookup failed");
            WyrdError::registry_unavailable("card registry unavailable")
        })?;
    row.map(ParsedCardRow::try_from).transpose().map_err(|e| {
        WyrdError::registry_invalid_card_spec(format!("stored card failed to parse: {e}"))
    })
}

/// The exact registered scope of each of `uids` that names a Card, in one
/// statement: the trusted family an authorization check needs when the
/// caller holds only a UID. A UID naming no Card is absent from the map.
///
/// # Errors
///
/// Returns the registry error when the read or decode fails.
pub async fn card_scopes(
    conn: &mut TenantConn<'_>,
    uids: &[CardUid],
) -> Result<std::collections::HashMap<CardUid, wyrd_spec::auth::CardPermissionScope>, WyrdError> {
    let ids: Vec<uuid::Uuid> = uids.iter().map(CardUid::as_uuid).collect();
    let rows = sqlx::query_as::<_, ScopeRow>(SELECT_SCOPES)
        .bind(&ids)
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(super::registry_db_error)?;
    rows.into_iter()
        .map(
            |ScopeRow {
                 card_uid: uid,
                 kind,
                 name,
             }| {
                let uid = CardUid::from_uuid(uid).map_err(super::registry_db_error)?;
                let kind: CardKind = serde_json::from_value(serde_json::Value::String(kind))
                    .map_err(super::registry_db_error)?;
                let name = CardName::new(name).map_err(super::registry_db_error)?;
                Ok((
                    uid.clone(),
                    wyrd_spec::auth::CardPermissionScope::version(kind, name, uid),
                ))
            },
        )
        .collect()
}
