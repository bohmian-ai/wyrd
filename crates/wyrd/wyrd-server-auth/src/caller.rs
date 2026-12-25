//! Transport-independent authenticated tenant caller context.

use bifrost_oracle::oracle::AuthorizedQueryContext;
use wyrd_runtime::{
    AcceptedAuthority, DelegationStep, Permission, Principal, PrincipalId, delegated_attribution,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::error::WyrdError;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::AuthMethod;
use wyrd_spec::vala::error::BifrostError;

use crate::principal::AuthenticatedPrincipal;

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
    /// order it produced. Every authenticated Wyrd boundary goes through here
    /// rather than building the struct field by field.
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

    /// This caller as Oracle's exact query context.
    ///
    /// The verified delegation chain and any SYSTEM executor travel with the
    /// effective principal so both local and forwarded execution build the
    /// same attributed read decision. The active continued span's `trace_id`
    /// travels too, or `fallback_trace_id` from an explicit inbound
    /// `traceparent` when no span continued one.
    ///
    /// The system owner is never a token caller's tenant: its diagnostic
    /// spans are read only through the platform telemetry routes, so a caller
    /// naming it is refused here.
    ///
    /// # Errors
    /// Returns the tenant invariant error if the principal and caller tenant
    /// disagree or name the system owner.
    pub fn query_context(
        &self,
        fallback_trace_id: Option<String>,
    ) -> Result<AuthorizedQueryContext, WyrdError> {
        if self.data_tenant_id == DataTenantId::SYSTEM_OWNER {
            return Err(BifrostError::QueryTenantInvariant.into());
        }
        let trace_id = wyrd_telemetry::continued_context()
            .map(|context| context.trace_id)
            .or(fallback_trace_id);
        AuthorizedQueryContext::try_new(
            self.principal.clone(),
            self.data_tenant_id,
            self.request_id.clone(),
            trace_id,
            AuthMethod::Jwt,
            Permission::bifrost_query_read(),
        )
        .map(|context| {
            context
                .with_delegation_chain(self.delegation_chain.clone())
                .executed_by(self.executed_by)
        })
        .map_err(Into::into)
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
