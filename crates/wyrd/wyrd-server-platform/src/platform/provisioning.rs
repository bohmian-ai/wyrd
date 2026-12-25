//! Tenant provisioning.
//!
//! Creating a tenant is one authorized operation that yields a *usable* tenant:
//! the directory row, its administrative principal, that principal's role, its
//! first credential, the tenant's builtin roles, and every canonical Bifrost
//! built-in table. Nothing partial is ever
//! presented as live — the tenant is promoted only once every piece exists.
//!
//! Provisioning necessarily crosses two boundaries. The directory row sits at
//! platform scope behind the operator role; the tenant's principal, roles, and
//! credential sit under row-level security inside the tenant. One transaction
//! cannot span both, so the order is chosen so that every failure leaves a
//! tenant that is visibly incomplete rather than one that looks live and has no
//! way in.

use secrecy::{ExposeSecret, SecretString};
use uuid::Uuid;
use wyrd_auth::passwords::{
    canonical_username, enrollment_code, hash_password, is_email_address, new_password,
};
use wyrd_auth::platform_authz::{
    PLATFORM_TENANTS_RESOURCE, PlatformAuthorization, PlatformAuthzError, tenant_resource,
    tenant_slug_resource,
};
use wyrd_auth::seed::seed_builtin_roles_for_tenant;
use wyrd_auth::social::SignupCredential;
use wyrd_runtime::Permission;
use wyrd_spec::auth::{
    Attribution, CreateTenantRequest, CreateTenantResponse, InvitationDelivery,
    OwnerInvitationView, PermissionScope, ProvisionedHumanAdmin, ProvisionedTenant,
    ProvisionedTenantAdmin, ScopedRoleAssignment, SecretBearer, Sha256Hex, TenantHumanAdmin,
    TenantListResponse, TenantStatusFilter,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::{DataTenantId, TenantSlug};
use wyrd_sql::queries::auth::owner_invitations::{
    DirectoryTenantRow, OwnerInvitationRow, OwnerLink, directory_tenant, list_tenants,
    record_owner_invitation_delivery, replace_owner_invitation, reserve_for_owner,
    revoke_owner_invitation,
};
use wyrd_sql::queries::auth::{
    SubjectColumns, advance_authorization_revision, insert_api_key, insert_role_binding,
    insert_service_account, list_api_key_metadata, provision_system_principal, revoke_api_key,
    role_by_name, tenant_admin_principal_id,
};
use wyrd_sql::queries::auth::{
    first_local_user, insert_local_user, insert_user, insert_user_identity,
    insert_verified_contact, linked_identity, set_password_hash,
};
use wyrd_sql::queries::platform::provisioning::{
    TenantClaim, claim_signup_tenant, hold_creation_attempt, insert_provisioning_tenant,
    mark_tenant_active, mark_tenant_failed, set_tenant_suspended,
};
use wyrd_sql::queries::platform::tenants::count_active_tenants;
use wyrd_sql::{OperatorPool, SqlError, TenantConn};

use crate::platform::builtins::BuiltinTables;
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::Arc;
use wyrd_server_auth::PlatformCaller;
use wyrd_server_http::DirectoryLimit;
use wyrd_server_outbox::ScribeOutbox;

/// Role a tenant administrative principal is granted at provisioning.
///
/// The tenant's own `admin` builtin, not a platform grant: the tenant
/// administrator is the root of trust *inside* one tenant and holds no
/// authority over the directory that created it.
const TENANT_ADMIN_ROLE: &str = "admin";

/// Lifetime of the credential handed back at provisioning.
///
/// Long, because it is the only way into a brand-new tenant and an operator may
/// not configure it immediately. Rotating it to something shorter-lived is the
/// tenant administrator's first available action.
/// Lifetime of the initial tenant-administrator credential.
const INITIAL_CREDENTIAL_LIFETIME: std::time::Duration = std::time::Duration::from_hours(8760);

/// Slugs a self-service signup may not claim, so no workspace can pose as
/// the service operator or its support, sign-in or mail surfaces. Operators
/// creating tenants through the platform API are not restricted.
const RESERVED_SIGNUP_SLUGS: &[&str] = &[
    "admin",
    "administrator",
    "api",
    "app",
    "auth",
    "billing",
    "help",
    "login",
    "mail",
    "platform",
    "root",
    "security",
    "signup",
    "status",
    "support",
    "system",
    "www",
    "wyrd",
];

/// Tenant provisioning failure.
#[derive(Debug, thiserror::Error)]
pub enum ProvisionError {
    /// The caller is not authorized to create tenants. Already audited.
    #[error("not authorized to provision tenants")]
    Denied,
    /// The slug is already taken by another tenant.
    #[error("tenant slug is already in use")]
    SlugTaken,
    /// The named tenant is not one that may be acted on: it does not exist,
    /// is soft-deleted, or is in a lifecycle state other than active. The
    /// causes deliberately share one variant so a refusal cannot be used to
    /// discover which tenants exist.
    #[error("no active tenant to act on")]
    TenantUnavailable,
    /// The named tenant is not waiting for its first administrator, so there
    /// is no invitation to replace or revoke.
    #[error("the tenant has no pending first administrator invitation")]
    NotReserved,
    /// The signup's creator already owns the owned-workspace cap of
    /// unretired signup-created tenants.
    #[error("the owned-workspace cap is reached")]
    WorkspaceLimit,
    /// A store write failed; the tenant is left visibly incomplete.
    #[error("tenant provisioning failed: {0}")]
    Store(String),
}

impl From<PlatformAuthzError> for ProvisionError {
    /// Carry an authorization outcome into the provisioning vocabulary.
    ///
    /// The two arms stay distinct on purpose: a denial is the caller's answer,
    /// and a transaction failure is a store fault that leaves the tenant
    /// visibly incomplete. Collapsing them would make a provisioning attempt
    /// indistinguishable from a refused one.
    fn from(error: PlatformAuthzError) -> Self {
        match error {
            PlatformAuthzError::Denied { .. } => Self::Denied,
            PlatformAuthzError::Transaction(error) => Self::Store(error.to_string()),
        }
    }
}

/// The proven person a public signup makes its new tenant's administrator.
#[derive(Debug, Clone, Copy)]
pub struct HumanOwner<'a> {
    /// The signup attempt the tenant claim names.
    pub attempt: Uuid,
    /// How the administrator signs in: a linked provider identity or a
    /// tenant-local password.
    pub credential: &'a SignupCredential,
    /// The identity's keyed creator pseudonym, kept on the tenant.
    pub creator_key: &'a [u8; 32],
}

/// A validated named local human administrator the operator flow creates
/// beside its administrative service account.
///
/// Built by [`LocalAdmin::admit`] before the tenant is claimed, so a refused
/// username, password or email claims nothing.
pub struct LocalAdmin {
    /// The canonical username.
    username: String,
    /// The password's PHC verifier.
    verifier: String,
    /// The optional unverified profile email.
    email: Option<String>,
    /// Where the administrator signs in.
    login_url: String,
}

impl Debug for LocalAdmin {
    /// Prints the username only; the verifier and email stay out of logs.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("LocalAdmin")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

impl LocalAdmin {
    /// Check `request` against the username, password and email rules
    /// without deriving a verifier; setup runs this before it claims
    /// anything.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] naming the refused field.
    pub fn check(request: &TenantHumanAdmin) -> Result<(), WyrdError> {
        Self::parts(request).map(|_| ())
    }

    /// Validate `request` and derive its password verifier, for an
    /// administrator who signs in at `login_url`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] naming the refused field, and
    /// [`WyrdError::Internal`] when derivation fails.
    pub async fn admit(request: &TenantHumanAdmin, login_url: String) -> Result<Self, WyrdError> {
        let (username, password, email) = Self::parts(request)?;
        Ok(Self {
            username,
            verifier: hash_password(password).await?,
            email,
            login_url,
        })
    }

    /// The canonical username, the policy-admitted password and the trimmed
    /// email of `request`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] naming the refused field.
    fn parts(
        request: &TenantHumanAdmin,
    ) -> Result<(String, SecretString, Option<String>), WyrdError> {
        let username = canonical_username(&request.username)?;
        let password = new_password(
            &SecretString::from(request.password.expose().to_owned()),
            "human_admin.password",
        )?;
        let email = match request.email.as_deref().map(str::trim) {
            None => None,
            Some(email) if is_email_address(email) => Some(email.to_owned()),
            Some(_) => {
                return Err(WyrdError::Validation {
                    message: "human_admin.email is not an email address".to_owned(),
                    details: serde_json::json!({ "field": "human_admin.email" }),
                });
            }
        };
        Ok((username, password, email))
    }
}

/// The tenant administrator a provisioning run establishes.
enum TenantOwner<'a> {
    /// The operator flow's administrative service account and its one-time
    /// key, and the named local human administrator when one was asked for.
    Bootstrap(Option<&'a LocalAdmin>),
    /// A signup's proven person, as a tenant User.
    Human(HumanOwner<'a>),
}

/// What [`TenantOwner`] provisioning established.
enum Established {
    /// The administrative service account and its credential, and the named
    /// human administrator when one was asked for.
    Bootstrap(ProvisionedTenantAdmin, Option<ProvisionedHumanAdmin>),
    /// The administrator User and the linked identity it signs in through.
    Human {
        /// The administrator User.
        user_id: Uuid,
        /// Its linked provider identity; `None` for a local password User.
        identity_id: Option<Uuid>,
    },
}

/// Provisions tenants on behalf of an authorized platform caller.
///
/// Provisioning is only correct as the ordered composition of two boundaries,
/// and this owner sequences both. It holds the platform one and borrows the
/// tenant one for the duration of a single call.
#[derive(Clone)]
pub struct TenantProvisioning {
    /// Platform boundary owning the tenant directory.
    ///
    /// The only durable capability this owner holds. Tenant-scoped work is
    /// lent to it as an already-acquired [`TenantConn`], so provisioning
    /// cannot open a transaction against a tenant its caller did not name.
    operator: OperatorPool,
    /// Process audit outbox every platform decision is staged on.
    audit: Arc<ScribeOutbox>,
    /// Built-in table inventory every tenant receives before promotion.
    builtins: BuiltinTables,
}

impl Debug for TenantProvisioning {
    /// Prints the handle without its boundaries, which have no inspectable state.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("TenantProvisioning").finish_non_exhaustive()
    }
}

impl TenantProvisioning {
    /// Bind provisioning to the platform boundary it owns, the process audit
    /// outbox its decisions are staged on, and the built-in inventory a new
    /// tenant receives.
    #[must_use]
    pub const fn new(
        operator: OperatorPool,
        audit: Arc<ScribeOutbox>,
        builtins: BuiltinTables,
    ) -> Self {
        Self {
            operator,
            audit,
            builtins,
        }
    }

    /// Claim the directory row and report which tenant the work belongs to.
    ///
    /// The first of provisioning's two phases. It is separate because the
    /// tenant transaction cannot be acquired before the directory has decided
    /// which tenant id the rows belong to: a resumed attempt adopts the failed
    /// attempt's id rather than the proposed one, and a connection bound to the
    /// discarded proposal would write the new tenant's rows nowhere useful.
    ///
    /// The authorization decision is staged on the process audit outbox before
    /// the directory row is written. On
    /// return the tenant exists but is not usable; the caller acquires a
    /// [`TenantConn`] for the claimed tenant and passes both to
    /// [`Self::provision`], or [`Self::reserve`], which owns every outcome from
    /// here including marking the tenant failed. The claim names a new creation
    /// attempt; once another attempt claims the tenant, this one can no longer
    /// write to it, reserve it, promote it or mark it failed.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Denied`] when the caller lacks
    /// `tenants:write`, [`ProvisionError::SlugTaken`] when the slug is in use,
    /// and [`ProvisionError::Store`] when a write fails.
    #[tracing::instrument(level = "info", skip(self, caller, display_name), err)]
    pub async fn claim(
        &self,
        caller: &PlatformCaller,
        slug: &TenantSlug,
        display_name: &str,
    ) -> Result<TenantClaim, ProvisionError> {
        // The handle must outlive the transaction it lends out.
        let authz = PlatformAuthorization::new(self.operator.clone(), Arc::clone(&self.audit) as _);
        let mut conn = authz
            .authorize(
                &caller.context,
                &Permission::tenant_create(),
                caller.request_id.as_str(),
                &tenant_slug_resource(slug.as_str()),
            )
            .await?;

        // A previously failed attempt at this slug is resumed under its own
        // tenant id rather than refused. Keeping the original id matters: the
        // failed attempt may already have written tenant-scoped rows, and a
        // second id would orphan them.
        let claim = insert_provisioning_tenant(&mut conn, slug.as_str(), display_name)
            .await
            .map_err(slug_or_store)?;
        conn.commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        Ok(claim)
    }

    /// Make a claimed tenant usable and return its one-time admin credential,
    /// creating `human_admin` as a local administrator User when given.
    ///
    /// The second phase, run against the tenant connection the caller acquired
    /// for the tenant [`Self::claim`] returned. The tenant-scoped work commits on
    /// its own boundary, and only then is the tenant promoted to active. Any
    /// failure — including a failure to acquire the connection at all — marks
    /// the tenant failed rather than leaving it to look live, which is why the
    /// acquisition result is passed in rather than unwrapped by the caller:
    /// the row is already committed, and only this owner knows how to retire
    /// it.
    ///
    /// # Errors
    /// Returns [`ProvisionError::SlugTaken`] when another attempt has claimed
    /// the tenant since, which changes nothing it owns, and
    /// [`ProvisionError::Store`] when the tenant connection could not be
    /// acquired, when any tenant-scoped write fails, or when the tenant could
    /// not be promoted. A store failure that also could not be recorded
    /// against the directory row names both causes.
    #[tracing::instrument(
        level = "info",
        skip(self, caller, human_admin, conn),
        fields(tenant = %claim.tenant_id, slug = %request.slug),
        err
    )]
    pub async fn provision(
        &self,
        caller: &PlatformCaller,
        claim: TenantClaim,
        request: CreateTenantRequest,
        human_admin: Option<LocalAdmin>,
        conn: Result<TenantConn<'_>, SqlError>,
    ) -> Result<CreateTenantResponse, ProvisionError> {
        let conn = match conn {
            Ok(conn) => conn,
            Err(error) => {
                return Err(self
                    .retire(claim, ProvisionError::Store(error.to_string()))
                    .await);
            }
        };
        let established = self
            .complete(
                claim,
                conn,
                TenantOwner::Bootstrap(human_admin.as_ref()),
                Attribution::direct(caller.principal_id()),
            )
            .await?;
        let Established::Bootstrap(admin, human_admin) = established else {
            return Err(ProvisionError::Store(
                "bootstrap provisioning established no credential".to_owned(),
            ));
        };
        Ok(CreateTenantResponse {
            tenant: ProvisionedTenant {
                id: claim.tenant_id,
                slug: request.slug,
                display_name: request.display_name,
                status: "active".to_owned(),
                protected: false,
                owner_invitation: None,
            },
            admin,
            human_admin,
        })
    }

    /// Initialize a claimed tenant and reserve it for the first administrator
    /// `recipient`, returning the invitation and its one-time code.
    ///
    /// The tenant receives its roles and built-in tables but no administrator
    /// and no credential, and stays `provisioning`: only redeeming the
    /// invitation activates it. A claim adopted from an interrupted headless
    /// creation is refused as taken, because that attempt's administrator may
    /// already exist and would share the tenant with the invited one.
    ///
    /// Any failure marks the tenant failed, exactly as in [`Self::provision`],
    /// so the slug can be reserved again.
    ///
    /// # Errors
    /// Returns [`ProvisionError::SlugTaken`] for such an adopted claim and when
    /// another attempt has claimed the tenant since, and
    /// [`ProvisionError::Store`] when the tenant connection could not be
    /// acquired or a write fails.
    #[tracing::instrument(
        level = "info",
        skip(self, caller, recipient, conn),
        fields(tenant = %claim.tenant_id),
        err
    )]
    pub async fn reserve(
        &self,
        caller: &PlatformCaller,
        claim: TenantClaim,
        recipient: &str,
        conn: Result<TenantConn<'_>, SqlError>,
    ) -> Result<(OwnerInvitationRow, SecretBearer), ProvisionError> {
        match self
            .initialize_and_reserve(caller, claim, recipient, conn)
            .await
        {
            Ok(reserved) => Ok(reserved),
            Err(error) => Err(self.retire(claim, error).await),
        }
    }

    /// The work of [`Self::reserve`], without its failure handling.
    ///
    /// # Errors
    /// As [`Self::reserve`].
    async fn initialize_and_reserve(
        &self,
        caller: &PlatformCaller,
        claim: TenantClaim,
        recipient: &str,
        conn: Result<TenantConn<'_>, SqlError>,
    ) -> Result<(OwnerInvitationRow, SecretBearer), ProvisionError> {
        let attribution = Attribution::direct(caller.principal_id());
        let mut conn = conn.map_err(|e| ProvisionError::Store(e.to_string()))?;
        hold(&mut conn, claim).await?;
        if tenant_admin_principal_id(&mut conn)
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?
            .is_some()
        {
            return Err(ProvisionError::SlugTaken);
        }
        seed_tenant(&mut conn, claim.tenant_id, attribution).await?;
        conn.commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        self.builtins
            .ensure_tenant(claim.tenant_id, attribution)
            .await
            .map_err(|error| ProvisionError::Store(error.to_string()))?;

        let (code, code_hash) = enrollment_code();
        let mut conn = self
            .operator
            .begin_platform_audited()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        let invitation = reserve_for_owner(
            &mut conn,
            claim,
            recipient,
            &[ScopedRoleAssignment {
                role: TENANT_ADMIN_ROLE.to_owned(),
                scope: PermissionScope::All,
            }],
            OwnerLink {
                code_hash: &code_hash,
                issuer: caller.principal_id().as_uuid(),
            },
        )
        .await
        .map_err(|e| ProvisionError::Store(e.to_string()))?
        .ok_or(ProvisionError::SlugTaken)?;
        conn.commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        Ok((invitation, code))
    }

    /// Replace the pending first-administrator invitation of a reserved
    /// tenant, for `recipient` when given, returning it with its new one-time
    /// code. The previous link stops working.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Denied`] when the caller lacks
    /// `tenants:write`, [`ProvisionError::NotReserved`] when the tenant is not
    /// waiting for its first administrator, and [`ProvisionError::Store`] when
    /// the write fails.
    #[tracing::instrument(level = "info", skip(self, caller, recipient), fields(tenant = %tenant_id), err)]
    pub async fn replace_owner_invitation(
        &self,
        caller: &PlatformCaller,
        tenant_id: DataTenantId,
        recipient: Option<&str>,
    ) -> Result<(OwnerInvitationRow, SecretBearer), ProvisionError> {
        // The handle must outlive the transaction it lends out.
        let authz = PlatformAuthorization::new(self.operator.clone(), Arc::clone(&self.audit) as _);
        let mut decision = authz
            .authorize(
                &caller.context,
                &Permission::tenant_create(),
                caller.request_id.as_str(),
                &tenant_resource(tenant_id),
            )
            .await?;
        let (code, code_hash) = enrollment_code();
        let replaced = replace_owner_invitation(
            &mut decision,
            tenant_id,
            recipient,
            OwnerLink {
                code_hash: &code_hash,
                issuer: caller.principal_id().as_uuid(),
            },
        )
        .await
        .map_err(|e| ProvisionError::Store(e.to_string()))?;
        decision
            .commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        replaced
            .map(|invitation| (invitation, code))
            .ok_or(ProvisionError::NotReserved)
    }

    /// Revoke the pending first-administrator invitation of a reserved tenant
    /// and mark the tenant failed, which frees its slug for another attempt.
    ///
    /// # Errors
    /// As [`Self::replace_owner_invitation`].
    #[tracing::instrument(level = "info", skip(self, caller), fields(tenant = %tenant_id), err)]
    pub async fn revoke_owner_invitation(
        &self,
        caller: &PlatformCaller,
        tenant_id: DataTenantId,
    ) -> Result<(), ProvisionError> {
        // The handle must outlive the transaction it lends out.
        let authz = PlatformAuthorization::new(self.operator.clone(), Arc::clone(&self.audit) as _);
        let mut decision = authz
            .authorize(
                &caller.context,
                &Permission::tenant_create(),
                caller.request_id.as_str(),
                &tenant_resource(tenant_id),
            )
            .await?;
        let revoked = revoke_owner_invitation(&mut decision, tenant_id)
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        decision
            .commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        if revoked {
            Ok(())
        } else {
            Err(ProvisionError::NotReserved)
        }
    }

    /// Record what became of emailing a tenant's first-administrator link.
    ///
    /// The mail was already sent or refused, so a failure is logged and the
    /// response still reports the outcome.
    pub async fn record_owner_delivery(
        &self,
        tenant_id: DataTenantId,
        code: &SecretBearer,
        delivery: InvitationDelivery,
    ) {
        let code_hash = Sha256Hex::digest(code.expose().as_bytes());
        if let Err(error) =
            record_owner_invitation_delivery(&self.operator, tenant_id, &code_hash, delivery).await
        {
            tracing::error!(error = %error, "the invitation send outcome was not recorded");
        }
    }

    /// Claim `request`'s slug for the public signup `owner.attempt`, or
    /// resume that attempt's own interrupted claim of it.
    ///
    /// No platform permission is evaluated: a proven, admitted signup
    /// confers exactly the authority to create this one tenant.
    ///
    /// # Errors
    /// Returns [`ProvisionError::SlugTaken`] when the slug belongs to another
    /// tenant or claim or is reserved, [`ProvisionError::WorkspaceLimit`] when
    /// the creator is at the owned-workspace cap, and
    /// [`ProvisionError::Store`] when the write fails.
    #[tracing::instrument(level = "info", skip(self, owner), fields(slug = %request.slug), err)]
    pub async fn claim_for_signup(
        &self,
        owner: &HumanOwner<'_>,
        request: &CreateTenantRequest,
    ) -> Result<TenantClaim, ProvisionError> {
        // A reserved slug answers exactly as a taken one, so a refusal says
        // only that the name is unavailable.
        if RESERVED_SIGNUP_SLUGS.contains(&request.slug.as_str()) {
            return Err(ProvisionError::SlugTaken);
        }
        claim_signup_tenant(
            &self.operator,
            request.slug.as_str(),
            &request.display_name,
            owner.attempt,
            owner.creator_key,
        )
        .await
        .map_err(slug_or_store)?
        .ok_or(ProvisionError::WorkspaceLimit)
    }

    /// Make a signup-claimed tenant usable with `owner` as its administrator
    /// User, and return that User and its linked identity, if any.
    ///
    /// The same initialization, promotion and failure handling as
    /// [`Self::provision`], except that the administrator is the proven
    /// person bound to the tenant `admin` role, and no service account or
    /// key is created. A resumed attempt keeps the User a failed one
    /// committed; a local one takes the resumed completion's password.
    ///
    /// # Errors
    /// As [`Self::provision`].
    #[tracing::instrument(level = "info", skip(self, owner, conn), fields(tenant = %claim.tenant_id), err)]
    pub async fn provision_for_signup(
        &self,
        claim: TenantClaim,
        owner: HumanOwner<'_>,
        conn: Result<TenantConn<'_>, SqlError>,
    ) -> Result<(Uuid, Option<Uuid>), ProvisionError> {
        let resumed = match conn {
            Ok(mut conn) => existing_owner(&mut conn, owner.credential)
                .await
                .map(|linked| (conn, linked))
                .map_err(|e| ProvisionError::Store(e.to_string())),
            Err(error) => Err(ProvisionError::Store(error.to_string())),
        };
        let (conn, linked) = match resumed {
            Ok(resumed) => resumed,
            Err(error) => return Err(self.retire(claim, error).await),
        };
        // The creator is the attributed author of everything initialized
        // for it, on a resumed attempt as on the first.
        let user_id = linked.map_or_else(Uuid::now_v7, |(user_id, _)| user_id);
        let attribution = Attribution::direct(wyrd_spec::auth::PrincipalId::new(user_id));
        match self
            .complete(claim, conn, TenantOwner::Human(owner), attribution)
            .await?
        {
            Established::Human {
                user_id,
                identity_id,
            } => Ok((user_id, identity_id)),
            Established::Bootstrap(..) => Err(ProvisionError::Store(
                "signup provisioning established no User".to_owned(),
            )),
        }
    }

    /// Establish `owner` and promote the tenant, or mark it failed.
    ///
    /// # Errors
    /// Returns [`ProvisionError::SlugTaken`] when another attempt has claimed
    /// the tenant since and [`ProvisionError::Store`] when any stage fails,
    /// after [`Self::retire`].
    async fn complete(
        &self,
        claim: TenantClaim,
        conn: TenantConn<'_>,
        owner: TenantOwner<'_>,
        attribution: Attribution,
    ) -> Result<Established, ProvisionError> {
        match self
            .establish_and_promote(conn, claim, owner, attribution)
            .await
        {
            Ok(established) => Ok(established),
            Err(error) => Err(self.retire(claim, error).await),
        }
    }

    /// Mark a claimed tenant failed because of `error`, and return the error
    /// to report.
    ///
    /// Any failure — including a failure to acquire the connection at all —
    /// marks the tenant failed rather than leaving it to look live; the row
    /// is already committed, and only this owner knows how to retire it. A
    /// tenant another attempt has claimed since is left to that attempt.
    async fn retire(&self, claim: TenantClaim, error: ProvisionError) -> ProvisionError {
        // Marking the tenant failed is what makes the slug retryable, so
        // failing to record it is surfaced rather than swallowed: the caller
        // otherwise retries against a row that will not be adopted until it
        // goes stale.
        match mark_tenant_failed(&self.operator, claim, &error.to_string()).await {
            Ok(()) => error,
            Err(mark) => ProvisionError::Store(format!(
                "{error}; the tenant could not be marked failed: {mark}"
            )),
        }
    }

    /// Establish the tenant's administration and built-in tables, then
    /// promote it to active.
    ///
    /// Promotion is the last stage and is part of what can fail: a tenant
    /// whose rows exist but that never became active is as unusable as one
    /// that never got its administrator or its built-in tables, so every
    /// failure reaches the caller's single failure path.
    ///
    /// # Errors
    /// Returns [`ProvisionError::SlugTaken`] when another attempt has claimed
    /// the tenant since, and [`ProvisionError::Store`] when a tenant-scoped
    /// write fails, when a built-in table cannot be ensured, or when the
    /// promotion write fails.
    async fn establish_and_promote(
        &self,
        conn: TenantConn<'_>,
        claim: TenantClaim,
        owner: TenantOwner<'_>,
        attribution: Attribution,
    ) -> Result<Established, ProvisionError> {
        let admin = self
            .establish_tenant_administration(conn, claim, owner, attribution)
            .await?;
        self.builtins
            .ensure_tenant(claim.tenant_id, attribution)
            .await
            .map_err(|error| ProvisionError::Store(error.to_string()))?;
        match mark_tenant_active(&self.operator, claim).await {
            Ok(true) => Ok(admin),
            Ok(false) => Err(ProvisionError::SlugTaken),
            Err(error) => Err(ProvisionError::Store(error.to_string())),
        }
    }

    /// List the tenant directory an operator administers, newest first: every
    /// live tenant matching the filters, or one page of them after the tenant
    /// `after` names. `search` and `status` apply before paging.
    ///
    /// Every lifecycle state is included, because the states an operator needs
    /// to see are precisely the non-active ones. Reading the directory is an
    /// authorized decision like any other and is audited as one.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Denied`] when the caller lacks `tenants:read`,
    /// and [`ProvisionError::Store`] when the read fails.
    #[tracing::instrument(level = "info", skip(self, caller), err)]
    pub(crate) async fn list(
        &self,
        caller: &PlatformCaller,
        after: Option<DataTenantId>,
        limit: DirectoryLimit,
        search: Option<&str>,
        status: Option<TenantStatusFilter>,
    ) -> Result<TenantListResponse, ProvisionError> {
        self.authorize_read(caller, PLATFORM_TENANTS_RESOURCE)
            .await?;
        let mut rows = list_tenants(
            &self.operator,
            after,
            limit.fetch(),
            search,
            status.map(TenantStatusFilter::as_str),
        )
        .await
        .map_err(|e| ProvisionError::Store(e.to_string()))?;
        let next = limit
            .page(&mut rows, |row| {
                DataTenantId::new(row.tenant.data_tenant_id)
            })
            .transpose()
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        Ok(TenantListResponse {
            tenants: rows
                .into_iter()
                .map(summarize)
                .collect::<Result<Vec<_>, _>>()?,
            next,
        })
    }

    /// Count the live tenants whose status is `active`, authorized and audited
    /// as a directory read.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Denied`] when the caller lacks `tenants:read`,
    /// and [`ProvisionError::Store`] when the count fails.
    #[tracing::instrument(level = "info", skip(self, caller), err)]
    pub(crate) async fn count_active(
        &self,
        caller: &PlatformCaller,
    ) -> Result<u64, ProvisionError> {
        self.authorize_read(caller, PLATFORM_TENANTS_RESOURCE)
            .await?;
        let count = count_active_tenants(&self.operator)
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        u64::try_from(count).map_err(|e| ProvisionError::Store(e.to_string()))
    }

    /// Read one tenant's directory row.
    ///
    /// Refuses an unknown or soft-deleted tenant with the same
    /// [`ProvisionError::TenantUnavailable`] every other miss uses, so an
    /// operator learns nothing from a refusal that a listing would not tell
    /// them anyway.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Denied`] when the caller lacks `tenants:read`,
    /// [`ProvisionError::TenantUnavailable`] when no such row exists, and
    /// [`ProvisionError::Store`] when the read fails.
    #[tracing::instrument(level = "info", skip(self, caller), fields(tenant = %tenant_id), err)]
    pub async fn inspect(
        &self,
        caller: &PlatformCaller,
        tenant_id: DataTenantId,
    ) -> Result<ProvisionedTenant, ProvisionError> {
        self.authorize_read(caller, &tenant_resource(tenant_id))
            .await?;
        directory_tenant(&self.operator, tenant_id)
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?
            .ok_or(ProvisionError::TenantUnavailable)
            .and_then(summarize)
    }

    /// Suspend a tenant or restore it.
    ///
    /// Suspension freezes admission without destroying anything: the tenant's
    /// rows, grants, and credentials survive, so resuming restores exactly what
    /// was there. The transition is conditional on the tenant currently holding
    /// the opposite state, so suspending a `provisioning` or `failed` tenant —
    /// or replaying either call — changes nothing and is refused rather than
    /// silently reported as done.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Denied`] when the caller lacks
    /// `tenants:suspend`, [`ProvisionError::TenantUnavailable`] when the tenant
    /// is not in the state the transition requires or is the platform system
    /// tenant, and
    /// [`ProvisionError::Store`] when the write fails.
    #[tracing::instrument(level = "info", skip(self, caller), fields(tenant = %tenant_id), err)]
    pub async fn set_suspended(
        &self,
        caller: &PlatformCaller,
        tenant_id: DataTenantId,
        suspended: bool,
    ) -> Result<(), ProvisionError> {
        // The handle must outlive the transaction it lends out.
        let authz = PlatformAuthorization::new(self.operator.clone(), Arc::clone(&self.audit) as _);
        let mut decision = authz
            .authorize(
                &caller.context,
                &Permission::tenant_suspend(),
                caller.request_id.as_str(),
                &tenant_resource(tenant_id),
            )
            .await?;

        // Both halves of the same plane, so both commit together. A transition
        // recorded as allowed that never applied — or an applied one with no
        // record — is exactly the mismatch the canonical audit rule forbids.
        // A missing tenant or one already in the requested state changes
        // nothing, but the permission was still evaluated, so the decision
        // commits alone before the stable refusal. A failed write commits
        // neither.
        // The platform's own system tenant owns platform-plane audit and is
        // never suspended; it is refused like any tenant not open to action.
        let applied = tenant_id != DataTenantId::SYSTEM_OWNER
            && set_tenant_suspended(&mut decision, tenant_id, suspended)
                .await
                .map_err(|e| ProvisionError::Store(e.to_string()))?;
        decision
            .commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        if applied {
            Ok(())
        } else {
            Err(ProvisionError::TenantUnavailable)
        }
    }

    /// Authorize and audit a directory read, then release the decision.
    ///
    /// The read itself runs outside this transaction: it touches only the
    /// directory the decision was recorded against, so holding the transaction
    /// open across it would buy nothing. `resource` is what the read was about
    /// — the whole directory, or the one tenant row being inspected.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Denied`] when the caller lacks `tenants:read`,
    /// and [`ProvisionError::Store`] when the commit fails.
    async fn authorize_read(
        &self,
        caller: &PlatformCaller,
        resource: &str,
    ) -> Result<(), ProvisionError> {
        let authz = PlatformAuthorization::new(self.operator.clone(), Arc::clone(&self.audit) as _);
        let decision = authz
            .authorize(
                &caller.context,
                &Permission::tenant_read(),
                caller.request_id.as_str(),
                resource,
            )
            .await?;
        decision
            .commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))
    }

    /// Create the tenant's administrative principal, roles, and credential,
    /// and its internal verification-result writer.
    ///
    /// One tenant-scoped transaction: the builtin roles, the credentialless
    /// SYSTEM writer and `owner` with its administrative grant all commit
    /// together, so the tenant either has a complete way in or none at all.
    /// SYSTEM provisioning is idempotent, so a resumed attempt keeps the
    /// writer a failed one already created.
    ///
    /// # Errors
    /// Returns [`ProvisionError::SlugTaken`], writing nothing, when another
    /// attempt has claimed the tenant since, and [`ProvisionError::Store`] when
    /// any write fails.
    async fn establish_tenant_administration(
        &self,
        mut conn: TenantConn<'_>,
        claim: TenantClaim,
        owner: TenantOwner<'_>,
        attribution: Attribution,
    ) -> Result<Established, ProvisionError> {
        hold(&mut conn, claim).await?;
        seed_tenant(&mut conn, claim.tenant_id, attribution).await?;
        let owner = match owner {
            TenantOwner::Bootstrap(human) => {
                return self
                    .establish_bootstrap_admin(conn, claim.tenant_id, human, attribution)
                    .await
                    .map(|(admin, human)| Established::Bootstrap(admin, human));
            }
            TenantOwner::Human(owner) => owner,
        };
        // A resumed attempt finds the User a failed one committed together
        // with its sign-in and grant, and keeps it.
        let existing = existing_owner(&mut conn, owner.credential)
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        let store = |e: sqlx::Error| ProvisionError::Store(e.to_string());
        if let Some((user_id, identity_id)) = existing {
            if let SignupCredential::Local { verifier, .. } = owner.credential {
                set_password_hash(&mut conn, user_id, verifier, false)
                    .await
                    .map_err(store)?;
            }
            conn.commit()
                .await
                .map_err(|e| ProvisionError::Store(e.to_string()))?;
            return Ok(Established::Human {
                user_id,
                identity_id,
            });
        }
        let user_id = attribution.sub_principal_id.as_uuid();
        let identity_id = match owner.credential {
            SignupCredential::Social {
                issuer,
                subject,
                email,
                ..
            } => {
                insert_user(&mut conn, user_id, Some(email), "oidc", None)
                    .await
                    .map_err(store)?;
                Some(
                    insert_user_identity(&mut conn, issuer, subject, user_id)
                        .await
                        .map_err(store)?,
                )
            }
            SignupCredential::Local {
                username, verifier, ..
            } => {
                insert_local_user(&mut conn, user_id, username, verifier, None)
                    .await
                    .map_err(store)?;
                None
            }
        };
        insert_verified_contact(&mut conn, user_id, owner.credential.contact())
            .await
            .map_err(store)?;
        self.grant_admin(
            &mut conn,
            SubjectColumns {
                user_id: Some(user_id),
                ..SubjectColumns::default()
            },
        )
        .await?;
        conn.commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
        Ok(Established::Human {
            user_id,
            identity_id,
        })
    }

    /// Bind the tenant `admin` role to `subject` at tenant scope and advance
    /// the authorization revision.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Store`] when the role is missing or a write
    /// fails.
    async fn grant_admin(
        &self,
        conn: &mut TenantConn<'_>,
        subject: SubjectColumns,
    ) -> Result<(), ProvisionError> {
        let role = role_by_name(conn, TENANT_ADMIN_ROLE)
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?
            .ok_or_else(|| ProvisionError::Store("tenant admin role was not seeded".to_owned()))?;
        insert_role_binding(
            conn,
            Uuid::now_v7(),
            role.id,
            subject,
            &wyrd_spec::auth::PermissionScope::All,
            wyrd_spec::auth::RoleSource::Direct,
        )
        .await
        .map_err(|e| ProvisionError::Store(e.to_string()))?;
        advance_authorization_revision(conn)
            .await
            .map(|_| ())
            .map_err(|e| ProvisionError::Store(e.to_string()))
    }

    /// The operator flow's administrator: the administrative service
    /// account, its grant and its one-time credential, and `human` as an
    /// administrator User, all in one tenant transaction.
    ///
    /// A resumed attempt keeps the local User a failed one committed, with
    /// its original password: the tenant's first local User is its human
    /// administrator until activation.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Store`] when any write fails.
    async fn establish_bootstrap_admin(
        &self,
        mut conn: TenantConn<'_>,
        data_tenant_id: DataTenantId,
        human: Option<&LocalAdmin>,
        attribution: Attribution,
    ) -> Result<(ProvisionedTenantAdmin, Option<ProvisionedHumanAdmin>), ProvisionError> {
        // A resumed attempt may find the administrative principal already
        // created by the failed one. Reusing it is what keeps the tenant's
        // identity stable across the retry; creating a second would leave the
        // first behind holding the same role.
        let principal_id = if let Some(existing) = tenant_admin_principal_id(&mut conn)
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?
        {
            // The failed attempt may have committed a credential before it
            // stopped, and its plaintext was never disclosed to anyone. A
            // retry returns exactly one usable way in, so every credential
            // this principal already holds is retired first rather than
            // left live and unaccounted for.
            for credential in list_api_key_metadata(&mut conn, existing)
                .await
                .map_err(|e| ProvisionError::Store(e.to_string()))?
            {
                revoke_api_key(&mut conn, credential.id)
                    .await
                    .map_err(|e| ProvisionError::Store(e.to_string()))?;
            }
            existing
        } else {
            let principal_id = Uuid::now_v7();
            insert_service_account(
                &mut conn,
                principal_id,
                "tenant_admin",
                None,
                "tenant-admin",
                Some("Tenant administrative principal"),
                attribution,
            )
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;
            principal_id
        };

        self.grant_admin(
            &mut conn,
            SubjectColumns {
                service_account_id: Some(principal_id),
                ..SubjectColumns::default()
            },
        )
        .await?;

        let plaintext = wyrd_auth::issue_api_key::WyrdApiKey::generate(data_tenant_id);
        let key_hash = wyrd_auth_issue::hash_secret(plaintext.secret.expose_secret());
        insert_api_key(
            &mut conn,
            Uuid::now_v7(),
            principal_id,
            &plaintext.prefix,
            &key_hash,
            attribution,
            Some(INITIAL_CREDENTIAL_LIFETIME),
        )
        .await
        .map_err(|e| ProvisionError::Store(e.to_string()))?;

        let human = match human {
            Some(human) => Some(self.establish_local_admin(&mut conn, human).await?),
            None => None,
        };

        conn.commit()
            .await
            .map_err(|e| ProvisionError::Store(e.to_string()))?;

        Ok((
            ProvisionedTenantAdmin {
                principal_id: wyrd_spec::auth::PrincipalId::new(principal_id),
                credential: SecretBearer::new(plaintext.secret.expose_secret().to_owned()),
            },
            human,
        ))
    }

    /// Create `human` as an administrator User on `conn`, or keep the local
    /// User an interrupted attempt already committed without resetting its
    /// password. The caller commits.
    ///
    /// # Errors
    /// Returns [`ProvisionError::Store`] when a read or write fails.
    async fn establish_local_admin(
        &self,
        conn: &mut TenantConn<'_>,
        human: &LocalAdmin,
    ) -> Result<ProvisionedHumanAdmin, ProvisionError> {
        let store = |e: sqlx::Error| ProvisionError::Store(e.to_string());
        let (user_id, username) =
            if let Some(existing) = first_local_user(conn).await.map_err(store)? {
                (existing.id, existing.username)
            } else {
                let user_id = Uuid::now_v7();
                insert_local_user(
                    conn,
                    user_id,
                    &human.username,
                    &human.verifier,
                    human.email.as_deref(),
                )
                .await
                .map_err(store)?;
                self.grant_admin(
                    conn,
                    SubjectColumns {
                        user_id: Some(user_id),
                        ..SubjectColumns::default()
                    },
                )
                .await?;
                (user_id, human.username.clone())
            };
        Ok(ProvisionedHumanAdmin {
            principal_id: wyrd_spec::auth::PrincipalId::new(user_id),
            username,
            login_url: human.login_url.clone(),
        })
    }
}

/// Keep the tenant on `conn` for `claim` until that transaction ends, so the
/// attempt that made it is the only one writing to the tenant.
///
/// # Errors
/// Returns [`ProvisionError::SlugTaken`] when another attempt has claimed the
/// tenant since, and [`ProvisionError::Store`] when the check fails.
async fn hold(conn: &mut TenantConn<'_>, claim: TenantClaim) -> Result<(), ProvisionError> {
    if hold_creation_attempt(conn, claim)
        .await
        .map_err(|e| ProvisionError::Store(e.to_string()))?
    {
        Ok(())
    } else {
        Err(ProvisionError::SlugTaken)
    }
}

/// Give the tenant on `conn` its builtin roles and credentialless SYSTEM
/// writer. Idempotent, so a resumed attempt repeats it; the caller commits.
///
/// # Errors
/// Returns [`ProvisionError::Store`] when a write fails.
async fn seed_tenant(
    conn: &mut TenantConn<'_>,
    data_tenant_id: DataTenantId,
    attribution: Attribution,
) -> Result<(), ProvisionError> {
    seed_builtin_roles_for_tenant(conn, data_tenant_id)
        .await
        .map_err(|e| ProvisionError::Store(e.to_string()))?;
    provision_system_principal(conn, attribution)
        .await
        .map_err(|e| ProvisionError::Store(e.to_string()))?;
    Ok(())
}

/// Distinguish a taken slug from a genuine store failure.
///
/// A slug collision is how two concurrent creations for the same tenant
/// converge on one row, so it is an expected outcome rather than a fault. The
/// SQL tier already classifies the violation; this only names what it means
/// here.
fn slug_or_store(error: SqlError) -> ProvisionError {
    match error {
        SqlError::UniqueViolation { .. } => ProvisionError::SlugTaken,
        other => ProvisionError::Store(other.to_string()),
    }
}

/// Project a directory row onto the wire tenant shape.
///
/// A stored id or slug that fails validation means the directory holds a row
/// no current write path could have produced, so it is reported as a store
/// failure rather than papered over with a substitute value an operator would
/// then act on.
///
/// # Errors
/// Returns [`ProvisionError::Store`] when the stored id is not a Wyrd tenant id
/// or the stored slug is not a valid slug.
fn summarize(row: DirectoryTenantRow) -> Result<ProvisionedTenant, ProvisionError> {
    let id = DataTenantId::new(row.tenant.data_tenant_id)
        .map_err(|e| ProvisionError::Store(e.to_string()))?;
    let owner_invitation = match (
        row.owner_recipient,
        row.owner_invited_at,
        row.owner_expires_at,
    ) {
        (Some(recipient), Some(created_at), Some(expires_at)) => Some(OwnerInvitationView {
            recipient,
            // The column's check admits only the three known labels.
            delivery: row
                .owner_delivery
                .as_deref()
                .and_then(InvitationDelivery::parse)
                .unwrap_or(InvitationDelivery::NotEmailed),
            created_at,
            expires_at,
        }),
        _ => None,
    };
    Ok(ProvisionedTenant {
        id,
        slug: row
            .tenant
            .slug
            .parse()
            .map_err(|e: wyrd_spec::ids::IdError| ProvisionError::Store(e.to_string()))?,
        display_name: row.tenant.display_name,
        status: row.tenant.status,
        protected: id == DataTenantId::SYSTEM_OWNER,
        owner_invitation,
    })
}

/// The User, and its linked identity if any, that an earlier interrupted run
/// of this signup already created for `credential`; `None` on a first run.
///
/// A local owner is the tenant's one local User, so a retry under another
/// username keeps the original administrator rather than adding a second.
///
/// # Errors
/// Returns a SQLx error when the read fails.
async fn existing_owner(
    conn: &mut TenantConn<'_>,
    credential: &SignupCredential,
) -> Result<Option<(Uuid, Option<Uuid>)>, sqlx::Error> {
    Ok(match credential {
        SignupCredential::Social {
            issuer, subject, ..
        } => linked_identity(conn, issuer, subject)
            .await?
            .map(|linked| (linked.user_id, Some(linked.id))),
        SignupCredential::Local { .. } => {
            first_local_user(conn).await?.map(|local| (local.id, None))
        }
    })
}
