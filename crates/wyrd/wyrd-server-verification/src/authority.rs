//! The tokenless read authority scheduled Drift retained-row reads run under.
//!
//! A scheduled Drift Verifier reads its retained observation rows in-process
//! as its tenant's SYSTEM principal (REQ-086); caller-submitted trace inputs
//! are read under the submitting caller's own authorization, not here. The
//! run's claim returns that principal's stable id from tenant-owned state,
//! and [`SystemReadAuthority::resolve`](wyrd_server_auth::SystemReadAuthority::resolve) turns it into an
//! authorized Oracle query context whose only permissions are
//! `bifrost_query:read` grants scoped by registered table UID to exactly the
//! tables the run reads. No token is minted or verified; Oracle's table
//! authorization enforces and audits every read under it like any caller's.
//!
//! Each read is recorded for the run's subject with SYSTEM as actor, and the
//! run's accepted delegation chain as history, through
//! [`SystemReadAuthority::serving`](wyrd_server_auth::SystemReadAuthority::serving); neither authorizes anything.
//!
//! Agent-check calls are not reads: they run under the execution's accepted authority
//! with SYSTEM as actor. [`BackgroundAuthority`] resolves that authority for
//! the runs Wyrd starts itself.

use wyrd_auth::issuance::{IssuanceError, TenantTokenIssuer};
use wyrd_runtime::AcceptedAuthority;
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::verifier_executions::ExecutionAuthority;
use wyrd_sql::{SqlError, TenantConn};

/// Why [`BackgroundAuthority::resolve`] accepted no authority.
#[derive(Debug)]
pub enum AuthorityRefusal {
    /// Recovery rejected the owner: its principal or tenant is not active, or
    /// its connection was revoked. The error is the catalog error the
    /// rejection maps to.
    Rejected(WyrdError),
    /// Wyrd could not decide: no tenant issuer is configured, the tenant has
    /// no SYSTEM principal, or recovery failed on corrupt stored state or
    /// signing. Not proof the owner was refused; work waiting on it retries.
    Unavailable,
}

/// Resolves the authority a background Verifier run is accepted under.
///
/// Scheduled runs serve their binding owner: at acceptance the owner family's
/// runtime account is freshly resolved under the binding's exact root through
/// the tenant issuer's [`scheduled`](TenantTokenIssuer::scheduled), on the
/// accepting transaction, and paired with the tenant SYSTEM principal as
/// actor. An account that is missing, inactive, or not admitted, an unusable
/// root, or a tenant without SYSTEM yields no authority and therefore no run;
/// nothing falls back to another identity.
#[derive(Clone)]
pub struct BackgroundAuthority {
    /// Tenant issuer that resolves the owner's current authority; `None`
    /// when no signing key is configured, so no background run is accepted.
    issuer: Option<TenantTokenIssuer>,
}

impl BackgroundAuthority {
    /// Resolve background authority through `issuer`.
    #[must_use]
    pub const fn new(issuer: Option<TenantTokenIssuer>) -> Self {
        Self { issuer }
    }

    /// The owner/SYSTEM authority a run serving `owner` under the exact
    /// `root` is accepted under, or why none was accepted in `conn`'s tenant.
    ///
    /// Reads SYSTEM and resolves the owner on `conn` without writing, so the
    /// resolution commits or rolls back with the run it authorizes. An
    /// inactive principal, tenant, or connection, or a root the account can
    /// no longer use, is [`AuthorityRefusal::Rejected`]; missing
    /// configuration, a missing SYSTEM principal, and corrupt or unsignable
    /// state are [`AuthorityRefusal::Unavailable`] and logged.
    ///
    /// # Errors
    /// Returns [`SqlError`] when a tenant read fails; the caller's
    /// transaction is then unusable and the work is retried.
    pub async fn resolve(
        &self,
        conn: &mut TenantConn<'_>,
        owner: PrincipalId,
        root: &CardUid,
    ) -> Result<Result<ExecutionAuthority, AuthorityRefusal>, SqlError> {
        let Some((issuer, system)) = self.system(conn, owner).await? else {
            return Ok(Err(AuthorityRefusal::Unavailable));
        };
        Self::accepted(
            owner,
            system,
            issuer.scheduled(conn, owner.as_uuid(), root).await,
        )
    }

    /// The accountable/SYSTEM authority a run serving `principal`, the
    /// tenant User or Service account accountable for the declaration that
    /// selected its binding, is accepted under, without a selected root.
    ///
    /// Resolved through [`TenantTokenIssuer::accountable`] on `conn` like
    /// [`Self::resolve`], with the same refusals.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    pub async fn accountable(
        &self,
        conn: &mut TenantConn<'_>,
        principal: PrincipalId,
    ) -> Result<Result<ExecutionAuthority, AuthorityRefusal>, SqlError> {
        let Some((issuer, system)) = self.system(conn, principal).await? else {
            return Ok(Err(AuthorityRefusal::Unavailable));
        };
        Self::accepted(
            principal,
            system,
            issuer.accountable(conn, principal.as_uuid()).await,
        )
    }

    /// The configured issuer and the tenant SYSTEM principal, or `None`,
    /// logged, when either is missing.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the SYSTEM read fails.
    async fn system(
        &self,
        conn: &mut TenantConn<'_>,
        owner: PrincipalId,
    ) -> Result<Option<(&TenantTokenIssuer, PrincipalId)>, SqlError> {
        let Some(issuer) = &self.issuer else {
            tracing::warn!(%owner, "no tenant issuer is configured; background run not accepted");
            return Ok(None);
        };
        let Some(system) = system_principal_id(conn)
            .await
            .map_err(SqlError::Query)?
            .map(PrincipalId::new)
        else {
            tracing::warn!(%owner, "the tenant has no SYSTEM principal; background run not accepted");
            return Ok(None);
        };
        Ok(Some((issuer, system)))
    }

    /// The authority `resolved` accepts with `system` as actor, or the
    /// refusal its issuance error maps to.
    ///
    /// # Errors
    /// Returns [`SqlError`] for a storage or database issuance failure.
    fn accepted(
        owner: PrincipalId,
        system: PrincipalId,
        resolved: Result<wyrd_auth_verify::VerifiedToken, IssuanceError>,
    ) -> Result<Result<ExecutionAuthority, AuthorityRefusal>, SqlError> {
        match resolved {
            Ok(verified) => Ok(AcceptedAuthority::new(
                &verified.principal,
                &verified.delegation_chain,
            )
            .map(|accepted| ExecutionAuthority::background(accepted, system))
            .map_err(|error| AuthorityRefusal::Rejected(WyrdError::from(error)))),
            Err(IssuanceError::Store(error)) => Err(error),
            Err(IssuanceError::Database(error)) => Err(SqlError::Query(error)),
            Err(
                error @ (IssuanceError::TenantNotAdmitting
                | IssuanceError::PrincipalInactive
                | IssuanceError::ConnectionInactive
                | IssuanceError::Wyrd(WyrdError::WorkloadUidRefused { .. })),
            ) => {
                tracing::info!(%owner, %error, "binding owner is refused; background run not accepted");
                Ok(Err(AuthorityRefusal::Rejected(WyrdError::from(error))))
            }
            Err(error) => {
                tracing::warn!(%owner, %error, "binding owner authority is unavailable; background run not accepted");
                Ok(Err(AuthorityRefusal::Unavailable))
            }
        }
    }
}
