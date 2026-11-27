//! Tenant-scoped persistence for server-derived CardRef relationships.
#![deny(missing_docs)]

// raw-query grep allowlist: relationship resolution uses runtime CardRef
// cardinality and FOR SHARE locking, so these tenant-bound statements remain
// explicit until the SQLx offline cache supports the relationship schema.

use uuid::Uuid;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;

use crate::tenant_conn::TenantConn;

const RELATION_OUTBOUND: &str = "outbound";

/// Recheck the exact external references preflight validated, holding row
/// locks until registration commits.
///
/// The preflight resolver runs in a separate transaction and validates the
/// body at each `(CardRef, CardUid)` pair. This second check is the write-time
/// authority: it locks only the row matching both the exact identity and the
/// expected UID and requires it to still be Active, so a replacement Card that
/// took the same identity after preflight is refused rather than bound
/// unvalidated. `FOR SHARE` then prevents a concurrent lifecycle update or
/// delete from invalidating the dependency before the relationship insert.
///
/// Cancellation drops the caller's uncommitted transaction, releasing every
/// lock taken here and persisting nothing.
///
/// # Errors
/// Returns `WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY` when the expected UID is
/// no longer the Active row at that identity, and the mapped database error
/// when the lookup fails. The caller's transaction rolls back on any error.
pub async fn recheck_active_card_refs(
    conn: &mut TenantConn<'_>,
    refs: &[(CardRef, CardUid)],
) -> Result<Vec<(CardRef, CardUid)>, WyrdError> {
    let mut resolved = Vec::with_capacity(refs.len());
    for (card_ref, expected_uid) in refs {
        let locked = sqlx::query_scalar::<_, Uuid>(
            "SELECT card_uid FROM wyrd.cards \
             WHERE kind = $1 AND name = $2 AND version = $3 \
               AND card_uid = $4 AND status = 'active' \
             FOR SHARE",
        )
        .bind(card_ref.kind.wire_name())
        .bind(card_ref.name.as_str())
        .bind(card_ref.version.as_str())
        .bind(expected_uid.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;
        if locked.is_none() {
            return Err(unresolved_dependency(card_ref));
        }
        let mut resolved_ref = card_ref.clone();
        resolved_ref.uid = Some(expected_uid.clone());
        resolved.push((resolved_ref, expected_uid.clone()));
    }
    Ok(resolved)
}

/// Persist exact UID-bearing outbound references in the caller's registration transaction.
///
/// Each edge stores the target's flat `kind`/`name`/`version` and its resolved
/// UID, and the source Card's `kind`/`name`/`version`, read from the source
/// row in the same statement, which inbound related pages are ordered by; a
/// repeated edge is a no-op. The helper never commits: the caller's
/// declaration transaction owns atomicity.
///
/// # Errors
/// Returns `WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY` for a reference without a
/// resolved UID, and registry unavailability when an insert fails, including
/// when `card_uid` names no Card.
pub async fn persist_outbound_relationships(
    conn: &mut TenantConn<'_>,
    card_uid: &CardUid,
    refs: &[CardRef],
) -> Result<(), WyrdError> {
    for card_ref in refs {
        let target_uid = card_ref
            .uid
            .as_ref()
            .ok_or_else(|| unresolved_dependency(card_ref))?;
        sqlx::query(
            "INSERT INTO wyrd.card_relationships \
                (card_uid, data_tenant_id, relation_kind, target_kind, \
                 target_name, target_version, target_uid, \
                 source_kind, source_name, source_version) \
             SELECT $1, wyrd.current_tenant(), $2, $3, $4, $5, $6, \
                    source.kind, source.name, source.version \
               FROM (SELECT 1) one \
               LEFT JOIN wyrd.cards source ON source.card_uid = $1 \
             ON CONFLICT DO NOTHING",
        )
        .bind(card_uid.as_uuid())
        .bind(RELATION_OUTBOUND)
        .bind(card_ref.kind.wire_name())
        .bind(card_ref.name.as_str())
        .bind(card_ref.version.as_str())
        .bind(target_uid.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;
    }
    Ok(())
}

fn unresolved_dependency(card_ref: &CardRef) -> WyrdError {
    let identity = card_ref.to_string();
    WyrdError::RegistryUnresolvedDependency {
        message: format!("card dependency {identity} was not found or is not Active"),
        details: serde_json::json!({ "card_ref": identity }),
    }
}

fn registry_db_error(error: impl std::fmt::Display) -> WyrdError {
    tracing::error!(%error, "card relationship database operation failed");
    WyrdError::registry_unavailable("card registry unavailable")
}
