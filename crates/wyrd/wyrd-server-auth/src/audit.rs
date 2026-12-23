//! Audited authorization decisions staged on the process Scribe outbox.
//!
//! Permissions block; audits do not. Every check evaluates the receiving
//! permission first, stages the decision (allowed or denied) on the process
//! [`ScribeOutbox`], and returns a typed [`WyrdError`] denial on refusal.

use wyrd_runtime::{Action, Permission, Resource};
use wyrd_server_outbox::{ScribeOutbox, audit_event_from_fields};
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::{AuditEvent, AuditOutcome};

use crate::caller::Caller;
use crate::errors::permission_deny_reason_to_wyrd;
use crate::state::ServerAuth;

/// Build a data-plane [`AuditEvent`] attributed to `caller`.
///
/// The row states what the boundary decided about `permission`, never whether
/// the admitted operation later succeeded.
#[must_use]
pub fn audit_event(
    caller: &Caller,
    operation: &str,
    resource: &str,
    permission: &str,
    outcome: AuditOutcome,
) -> AuditEvent {
    audit_event_from_fields(
        caller.request_id.clone(),
        caller.attribution(),
        caller.principal.kind.tag(),
        caller.principal.credential_id,
        &caller.delegation_chain,
        operation,
        resource,
        permission,
        outcome,
    )
}

/// Evaluate one receiving permission and stage the verdict exactly once.
///
/// Use [`authorize_recording_denial`] instead when the allowed row must carry
/// an operation-specific detail before it is staged.
///
/// # Errors
/// Returns the mapped denial error when the principal lacks `required`.
pub fn authorize(
    auth: &ServerAuth,
    outbox: &ScribeOutbox,
    caller: &Caller,
    required: &Permission,
    operation: &str,
    resource: &str,
) -> Result<(), WyrdError> {
    let allowed = authorize_recording_denial(auth, outbox, caller, required, operation, resource)?;
    outbox.stage(caller.data_tenant_id, allowed);
    Ok(())
}

/// Evaluate one receiving permission, stage a denial, and hand back the allowed row.
///
/// A denial is staged here because it carries no operation detail. The
/// returned `Allowed` event is *not* yet staged: the caller enriches it with
/// its operation-specific detail and MUST stage it on `outbox` before
/// performing the operation, so every evaluated allowance is recorded whether
/// or not the operation later succeeds.
///
/// # Errors
/// Returns the mapped denial error when the principal lacks `required`.
pub fn authorize_recording_denial(
    auth: &ServerAuth,
    outbox: &ScribeOutbox,
    caller: &Caller,
    required: &Permission,
    operation: &str,
    resource: &str,
) -> Result<AuditEvent, WyrdError> {
    if let Err(reason) = auth
        .permission_check
        .check(&caller.principal, required)
        .into_result()
    {
        let denied = audit_event(
            caller,
            operation,
            resource,
            &required.to_string(),
            AuditOutcome::Denied,
        );
        outbox.stage(caller.data_tenant_id, denied);
        return Err(permission_deny_reason_to_wyrd(reason));
    }
    Ok(audit_event(
        caller,
        operation,
        resource,
        &required.to_string(),
        AuditOutcome::Allowed,
    ))
}

/// Evaluate and audit the `service_accounts:write` gate for one admin operation.
///
/// Credential administration shares one permission across issuance, trusted
/// issuers, workload bindings, and principal revocation. A denial is staged
/// here; the returned `Allowed` event lets the handler attach its
/// operation-specific detail and MUST be staged on `outbox` before the handler
/// performs the operation.
///
/// # Errors
/// Returns [`WyrdError::PermissionDeniedRbac`] when the configured checker
/// denies `service_accounts:write`.
pub fn authorize_service_accounts_write(
    auth: &ServerAuth,
    outbox: &ScribeOutbox,
    caller: &Caller,
    action: &str,
    operation: &str,
    resource: &str,
) -> Result<AuditEvent, WyrdError> {
    let required = Permission::service_accounts_write();
    authorize_recording_denial(auth, outbox, caller, &required, operation, resource).map_err(
        |error| match error {
            WyrdError::PermissionDeniedRbac { .. } => WyrdError::PermissionDeniedRbac {
                message: format!("{required} permission required to {action}"),
                details: serde_json::json!({ "required": required.to_string() }),
            },
            other => other,
        },
    )
}

/// Evaluate and audit the scoped `verifier:run` gate required to stage File
/// evidence before a Verifier execution names a specific Verifier UID.
///
/// Planning and every shared storage operation on a File upload session are
/// admitted this way: any scoped `verifier:run` grant permits staging, while
/// execution still requires authorization on the exact Verifier.
///
/// # Errors
/// Returns [`WyrdError::PermissionDeniedRbac`] when the caller holds no
/// `verifier:run` grant of any scope.
pub fn authorize_evidence(
    outbox: &ScribeOutbox,
    caller: &Caller,
    operation: &str,
    resource: &str,
) -> Result<(), WyrdError> {
    let required = Permission::verifier_run_any();
    let allowed = caller
        .principal
        .effective_permissions
        .covers_operation(&Resource::Verifier, &Action::Run);
    let outcome = if allowed {
        AuditOutcome::Allowed
    } else {
        AuditOutcome::Denied
    };
    outbox.stage(
        caller.data_tenant_id,
        audit_event(caller, operation, resource, &required.to_string(), outcome),
    );
    if allowed {
        Ok(())
    } else {
        Err(WyrdError::PermissionDeniedRbac {
            message: format!(
                "principal {} lacks any verifier:run grant",
                caller.principal.id
            ),
            details: serde_json::json!({
                "required": required,
                "principal": caller.principal.id.to_string(),
            }),
        })
    }
}
