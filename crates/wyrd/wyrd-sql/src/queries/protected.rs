//! Storage for public projections of isolated protected executions.
// raw-query grep allowlist: protected tables post-date the SQLx offline cache.

use serde_json::Value;
use wyrd_semver::VersionBlock;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardName, ExecutionId};
use wyrd_spec::protected::ProtectedExecutionResult;
use wyrd_spec::reference::CardRef;

use crate::TenantConn;

/// Check the exact public identity of a protected Verifier, including revoked
/// publications whose historical grants remain valid.
///
/// # Errors
/// Returns a database error if the publication cannot be read.
pub async fn scope_exists(
    conn: &mut TenantConn<'_>,
    scope: &CardPermissionScope,
) -> Result<bool, sqlx::Error> {
    let CardPermissionScope::Version {
        kind: CardKind::Verifier,
        name,
        uid,
    } = scope
    else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM wyrd.protected_verifier_publications
         WHERE verifier_uid = $1 AND verifier_name = $2)",
    )
    .bind(uid.as_uuid())
    .bind(name.as_str())
    .fetch_one(&mut **conn.transaction())
    .await
}

/// Check whether an ordinary Verifier identity is reserved by a publication.
/// Call while holding the Card version-line lock, including for revoked bindings.
///
/// # Errors
/// Returns a database error when the reservation cannot be checked.
pub async fn reserved(
    conn: &mut TenantConn<'_>,
    name: &CardName,
    version: &VersionBlock,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM wyrd.protected_verifier_publications
         WHERE verifier_name = $1 AND verifier_version = $2)",
    )
    .bind(name.as_str())
    .bind(version.as_str())
    .fetch_one(&mut **conn.transaction())
    .await
}

/// Change the publication only when its identity and binding have not changed.
///
/// # Errors
/// Returns a database error on failure; `false` means a conflicting binding.
pub async fn publish(
    conn: &mut TenantConn<'_>,
    verifier: &CardRef,
    digest: &str,
    actor: PrincipalId,
    enabled: bool,
) -> Result<bool, sqlx::Error> {
    let Some(uid) = &verifier.uid else {
        return Ok(false);
    };
    if !enabled {
        let changed = sqlx::query(
            "UPDATE wyrd.protected_verifier_publications
                SET enabled = false, changed_by = $5, changed_at = statement_timestamp()
              WHERE verifier_uid = $1 AND verifier_name = $2
                AND verifier_version = $3 AND binding_digest = $4",
        )
        .bind(uid.as_uuid())
        .bind(verifier.name.as_str())
        .bind(verifier.version.as_str())
        .bind(digest)
        .bind(actor.as_uuid())
        .execute(&mut **conn.transaction())
        .await?;
        return Ok(changed.rows_affected() == 1);
    }
    let result = sqlx::query(
        "INSERT INTO wyrd.protected_verifier_publications
          (data_tenant_id, verifier_uid, verifier_name, verifier_version, binding_digest, enabled, changed_by)
         VALUES (wyrd.current_tenant(), $1, $2, $3, $4, $5, $6)
         ON CONFLICT (data_tenant_id, verifier_uid) DO UPDATE SET enabled = EXCLUDED.enabled,
           changed_by = EXCLUDED.changed_by, changed_at = statement_timestamp()
         WHERE protected_verifier_publications.verifier_name = EXCLUDED.verifier_name
           AND protected_verifier_publications.verifier_version = EXCLUDED.verifier_version
           AND protected_verifier_publications.binding_digest = EXCLUDED.binding_digest",
    ).bind(uid.as_uuid()).bind(verifier.name.as_str()).bind(verifier.version.as_str())
        .bind(digest).bind(enabled).bind(actor.as_uuid())
        .execute(&mut **conn.transaction()).await?;
    Ok(result.rows_affected() == 1)
}

/// Check that the exact deployment binding is currently published.
///
/// # Errors
/// Returns a database error if the publication cannot be read.
pub async fn published(
    conn: &mut TenantConn<'_>,
    verifier: &CardRef,
    digest: &str,
) -> Result<bool, sqlx::Error> {
    let Some(uid) = &verifier.uid else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM wyrd.protected_verifier_publications
        WHERE verifier_uid = $1 AND verifier_name = $2 AND verifier_version = $3
          AND binding_digest = $4 AND enabled)",
    )
    .bind(uid.as_uuid())
    .bind(verifier.name.as_str())
    .bind(verifier.version.as_str())
    .bind(digest)
    .fetch_one(&mut **conn.transaction())
    .await
}

/// Store only the approved projection.
///
/// # Errors
/// Returns a database error if the result cannot be stored.
pub async fn record(
    conn: &mut TenantConn<'_>,
    result: &ProtectedExecutionResult,
    private_execution: ExecutionId,
) -> Result<(), sqlx::Error> {
    let (Some(verifier), Some(subject)) = (&result.verifier.uid, &result.subject.uid) else {
        return Err(sqlx::Error::Protocol("missing public identity".into()));
    };
    sqlx::query(
        "INSERT INTO wyrd.protected_execution_results
        (data_tenant_id, execution_id, verifier_uid, subject_uid, projection, private_execution_id)
        VALUES (wyrd.current_tenant(), $1, $2, $3, $4, $5)",
    )
    .bind(result.execution_id.as_uuid())
    .bind(verifier.as_uuid())
    .bind(subject.as_uuid())
    .bind(sqlx::types::Json(result))
    .bind(private_execution.as_uuid())
    .execute(&mut **conn.transaction())
    .await?;
    Ok(())
}

/// Read a public projection for authorization by its current caller.
///
/// # Errors
/// Returns a database error if the result cannot be read.
pub async fn result(
    conn: &mut TenantConn<'_>,
    id: ExecutionId,
) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT projection FROM wyrd.protected_execution_results WHERE execution_id = $1",
    )
    .bind(id.as_uuid())
    .fetch_optional(&mut **conn.transaction())
    .await
}
