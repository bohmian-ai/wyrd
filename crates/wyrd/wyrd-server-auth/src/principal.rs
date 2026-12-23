//! Verified Wyrd principal holding both effective principal and delegation chain.

use std::sync::Arc;

use wyrd_auth::authority::AuthorityCache;
use wyrd_auth::issuance::select_request_root;
use wyrd_auth_verify::VerifiedToken;
use wyrd_runtime::{DelegationStep, Principal, needs_root_resolution};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_sql::WyrdPostgres;

/// Verified Wyrd principal carrying its effective principal and verified `act`
/// delegation chain.
///
/// The complete verifier result is retained rather than narrowed to the
/// effective principal: delegation-aware surfaces — MCP attribution and audit
/// in particular — need the same token's initiator-first `act` chain, and
/// reconstructing it downstream would mean trusting something other than the
/// verifier. Consumers that require an owned [`Principal`] use the
/// `From<AuthenticatedPrincipal>` conversion; everything else borrows.
#[derive(Debug, Clone)]
pub struct AuthenticatedPrincipal {
    /// Verified token backing both the effective principal and its `act` chain.
    verified: Arc<VerifiedToken>,
}

impl AuthenticatedPrincipal {
    /// Wrap a verifier result and route the current request's tenant span
    /// copies to the verified tenant and principal.
    ///
    /// Callers must pass only tokens produced by the verification or session
    /// resolution pipeline; passing an unverified token would bypass
    /// authentication.
    #[must_use]
    pub fn from_verified(verified: Arc<VerifiedToken>) -> Self {
        wyrd_telemetry::bind_tenant_route(wyrd_telemetry::TenantSpanRoute {
            tenant: verified.principal.tenant_id,
            attribution: wyrd_runtime::delegated_attribution(
                &verified.principal,
                &verified.delegation_chain,
            ),
        });
        Self { verified }
    }

    /// The verified effective principal, with its resolved permissions.
    #[must_use]
    pub fn principal(&self) -> &Principal {
        &self.verified.principal
    }

    /// The verified delegation chain in initiator-first order, empty when the
    /// token carries no `act` claim.
    #[must_use]
    pub fn delegation_chain(&self) -> &[DelegationStep] {
        &self.verified.delegation_chain
    }

    /// The verified token, for an owner that takes it by value.
    #[must_use]
    pub fn into_verified(self) -> VerifiedToken {
        Arc::unwrap_or_clone(self.verified)
    }

    /// Apply a request's optional `x-wyrd-workload-uid` selector.
    ///
    /// A bearer already signing `root` is returned unchanged without a store
    /// read; a rootless bearer is narrowed to `root` under its signed Card
    /// access by [`select_request_root`] over `authority`'s root graph, which
    /// reads `postgres` only on a miss and records no activity.
    ///
    /// # Errors
    /// Returns [`WyrdError::SignedWorkloadMismatch`] for a different signed
    /// root, [`WyrdError::WorkloadUidRefused`] for an unusable root, and
    /// [`WyrdError::AuthVerifyUnavailable`] when the tenant store is
    /// unavailable.
    pub async fn select_root(
        self,
        authority: &AuthorityCache,
        postgres: &WyrdPostgres,
        root: Option<&CardUid>,
    ) -> Result<Self, WyrdError> {
        let Some(root) = root else {
            return Ok(self);
        };
        let principal = &self.verified.principal;
        if !needs_root_resolution(principal, &self.verified.delegation_chain, root)? {
            return Ok(self);
        }
        Ok(
            select_request_root(authority, postgres, &self.verified, root)
                .await?
                .map_or(self, |selected| Self::from_verified(Arc::new(selected))),
        )
    }
}

impl From<AuthenticatedPrincipal> for Principal {
    fn from(value: AuthenticatedPrincipal) -> Self {
        value.verified.principal.clone()
    }
}
