use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use wyrd_runtime::{
    AcceptedAuthority, DelegationStep, Principal, PrincipalId, delegated_attribution,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::request_id::RequestId;

use crate::components::auth::{AuthenticatedPrincipal, token_extract};
use crate::http::error::WyrdErrorResponse;
use crate::state::AppState;

/// Authenticated caller context used by tenant-scoped service code.
#[derive(Debug, Clone)]
pub struct Caller {
    /// Resolved tenant isolation key for data-plane access.
    pub data_tenant_id: DataTenantId,
    /// Authenticated principal.
    ///
    /// This is the *effective* principal — the identity every authorization
    /// decision is made against. Delegation never displaces it.
    pub principal: Principal,
    /// Request correlation ID.
    pub request_id: RequestId,
    /// Verified initiator-first delegation chain, empty for a nondelegated
    /// caller.
    ///
    /// Attribution only: the chain says who was acting for whom and is copied
    /// into the audit record, while authorization stays bound to
    /// [`Self::principal`]. It is only ever populated from a verifier result,
    /// never from tool arguments, request bodies, or arbitrary headers.
    pub delegation_chain: Vec<DelegationStep>,
    /// The tenant SYSTEM principal when Wyrd itself executes work this
    /// caller's request caused, such as a Verifier's agent-check calls; `None` when
    /// the caller performs the work.
    ///
    /// Changes only the recorded actor. Authority stays [`Self::principal`]
    /// and the chain stays its audit history, so handing execution to SYSTEM
    /// neither widens nor erases the accepted delegated restrictions.
    pub executed_by: Option<PrincipalId>,
}

impl Caller {
    /// Derives the tenant-scoped caller from one already verified principal.
    ///
    /// Tenant, effective principal, and delegation chain are taken together
    /// from the same [`AuthenticatedPrincipal`] so they cannot disagree: the
    /// tenant is the principal's own, and the chain is the verifier's, in the
    /// order it produced. Every authenticated Wyrd boundary — the HTTP
    /// extractor below and the MCP handler — goes through here rather than
    /// building the struct field by field, which is what previously let the
    /// chain be silently dropped at one of them.
    #[must_use]
    pub fn from_authenticated(principal: &AuthenticatedPrincipal, request_id: RequestId) -> Self {
        let delegation_chain = principal.delegation_chain().to_vec();
        let principal = principal.principal().clone();
        Self {
            data_tenant_id: principal.tenant_id,
            principal,
            request_id,
            delegation_chain,
            executed_by: None,
        }
    }

    /// The caller deferred work runs as: the `authority` its run accepted,
    /// executed by Wyrd as `system`, the tenant SYSTEM principal.
    ///
    /// The effective principal and delegation chain are exactly the stored
    /// ones, so a queued Verifier's agent-check calls are checked against what was
    /// accepted and record its subject with SYSTEM as actor.
    #[must_use]
    pub fn accepted(authority: &AcceptedAuthority, system: PrincipalId) -> Self {
        Self {
            data_tenant_id: authority.principal.tenant_id,
            principal: authority.principal.clone(),
            request_id: RequestId::now_v7(),
            delegation_chain: authority.delegation_chain.clone(),
            executed_by: Some(system),
        }
    }

    /// The same accepted authority, executed by Wyrd as `system`, the tenant
    /// SYSTEM principal: work the caller's request caused keeps its subject
    /// and authority and records SYSTEM as its actor.
    #[must_use]
    pub fn executed_by_system(mut self, system: PrincipalId) -> Self {
        self.executed_by = Some(system);
        self
    }

    /// Who this caller's work is for and who performs it.
    ///
    /// The subject is the effective principal. The actor is the SYSTEM
    /// executor when Wyrd performs the work, otherwise the verified chain's
    /// current (outermost, last-flattened) actor, otherwise the principal
    /// itself.
    #[must_use]
    pub fn attribution(&self) -> Attribution {
        let verified = delegated_attribution(&self.principal, &self.delegation_chain);
        self.executed_by
            .map_or(verified, |actor| verified.executed_by(actor))
    }
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = WyrdErrorResponse;

    /// Resolve the authenticated principal and the request id a served
    /// handler needs, so every handler takes one already-verified `Caller`.
    ///
    /// # Errors
    /// Returns [`WyrdErrorResponse`] when authentication fails — no usable
    /// token, an invalid or expired one, or no configured verifier — or when
    /// the request carries no request id.
    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let principal = AuthenticatedPrincipal::from_request_parts(parts, state).await?;
        let request_id = token_extract::request_id(parts)?;

        Ok(Self::from_authenticated(&principal, request_id))
    }
}

#[cfg(test)]
mod pg_tests {
    use crate::components::auth::Caller;
    use crate::components::auth::test_support::{mint_test_user_jwt, test_state};
    use axum::extract::FromRequestParts;
    use axum::http::Request;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::request_id::RequestId;

    #[tokio::test]
    async fn caller_data_tenant_id_sourced_from_principal() {
        let tenant = DataTenantId::new_v7();
        let state = test_state().await;
        let token = mint_test_user_jwt(&state, tenant, chrono::Duration::minutes(5));
        let mut parts = Request::builder()
            .uri("/v1/tenants/test-tenant-1/cards/upload/init")
            .header("x-wyrd-access-token", format!("Bearer {token}"))
            .body(())
            .expect("request builds")
            .into_parts()
            .0;
        parts.extensions.insert(
            RequestId::parse(&uuid::Uuid::now_v7().to_string()).expect("request id parses"),
        );

        let caller = Caller::from_request_parts(&mut parts, &state)
            .await
            .expect("caller extracts");

        assert_eq!(caller.data_tenant_id, tenant);
        assert_eq!(caller.principal.tenant_id, tenant);
    }
}
