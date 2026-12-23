//! Field-level data-plane [`AuditEvent`] builders.
//!
//! Outbox builds and stages audit events from explicit attribution fields so
//! lower-tier owners (such as Bifrost peer security audit) never depend on
//! HTTP extractors, `Caller`, or `AppState`.

use uuid::Uuid;
use wyrd_runtime::DelegationStep;
use wyrd_spec::auth::{Attribution, PrincipalKindTag};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{AuditDetail, AuditEvent, AuditOutcome};

/// Build a data-plane [`AuditEvent`] from explicit caller attribution fields.
///
/// `card_ref` is left `None` (writer-identity card is never a per-row data
/// column). When `delegation_chain` is non-empty, an attribution-only detail
/// is attached; non-delegated callers keep `detail: None` so historical and
/// current non-delegated rows hash identically.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "explicit field builder preserves zero-allocation attribution projection without coupling to Caller"
)]
pub fn audit_event_from_fields(
    request_id: RequestId,
    attribution: Attribution,
    sub_principal_kind: PrincipalKindTag,
    credential_id: Option<Uuid>,
    delegation_chain: &[DelegationStep],
    operation: &str,
    resource: &str,
    permission: &str,
    outcome: AuditOutcome,
) -> AuditEvent {
    let detail = if delegation_chain.is_empty() {
        None
    } else {
        Some(AuditDetail::DelegationAttribution {
            delegation_chain: wyrd_runtime::audit_delegation_chain(delegation_chain),
        })
    };
    AuditEvent {
        request_id,
        trace_id: None,
        operation: operation.to_owned(),
        resource: resource.to_owned(),
        card_ref: None,
        sub_principal_id: attribution.sub_principal_id,
        sub_principal_kind,
        act_principal_id: attribution.act_principal_id,
        credential_id,
        permission: permission.to_owned(),
        outcome,
        detail,
    }
}

/// Build an [`AuditEvent`] for a pre-authentication attempt, attributed to
/// the unresolved-identity pair ([`wyrd_spec::auth::PLATFORM_AUDIT_PRINCIPAL`]
/// as both subject and actor).
#[must_use]
pub fn audit_event_unauthenticated(
    request_id: RequestId,
    operation: &str,
    resource: &str,
    permission: &str,
    outcome: AuditOutcome,
) -> AuditEvent {
    let unresolved = Attribution::unresolved();
    AuditEvent {
        request_id,
        trace_id: None,
        operation: operation.to_owned(),
        resource: resource.to_owned(),
        card_ref: None,
        sub_principal_id: unresolved.sub_principal_id,
        sub_principal_kind: PrincipalKindTag::Service,
        act_principal_id: unresolved.act_principal_id,
        credential_id: None,
        permission: permission.to_owned(),
        outcome,
        detail: None,
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;
    use wyrd_spec::auth::{Attribution, PrincipalId, PrincipalKindTag};
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::AuditOutcome;

    use super::{audit_event_from_fields, audit_event_unauthenticated};

    #[test]
    fn field_audit_builders_preserve_attribution_and_unresolved_defaults() {
        let sub = PrincipalId::new(Uuid::now_v7());
        let act = PrincipalId::new(Uuid::now_v7());
        let req = RequestId::now_v7();
        let event = audit_event_from_fields(
            req.clone(),
            Attribution::new(sub, act),
            PrincipalKindTag::Service,
            None,
            &[],
            "cards.get",
            "card/a",
            "cards:read",
            AuditOutcome::Allowed,
        );
        assert_eq!(event.request_id, req);
        assert_eq!(event.sub_principal_id, sub);
        assert_eq!(event.act_principal_id, act);
        assert!(event.detail.is_none());

        let unauth = audit_event_unauthenticated(
            RequestId::now_v7(),
            "oracle.peer",
            "peer/ticket",
            "peer:execute",
            AuditOutcome::Denied,
        );
        assert_eq!(
            unauth.sub_principal_id,
            Attribution::unresolved().sub_principal_id
        );
        assert_eq!(
            unauth.act_principal_id,
            Attribution::unresolved().act_principal_id
        );
        assert_eq!(unauth.sub_principal_kind, PrincipalKindTag::Service);
        assert_eq!(unauth.outcome, AuditOutcome::Denied);
    }
}
