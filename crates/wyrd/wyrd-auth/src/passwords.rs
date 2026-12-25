//! Local password policy and verification for tenant Users.
//!
//! A local User signs in with a canonical tenant-local username and a
//! password. Passwords are normalized to NFC, must be 15–128 characters with
//! no control characters, and are refused when they appear in the bundled
//! common-password list, compared case-insensitively. The list is the
//! 15–128-character, control-free, lowercase-deduplicated subset of
//! `xato-net-10-million-passwords-1000000.txt` from `SecLists` (MIT licence,
//! Daniel Miessler and contributors). The verifier is one Argon2id PHC string
//! at the library's baseline parameters (19456 KiB, two passes, one lane) with
//! a fresh random salt; a verifier at older parameters is replaced after the
//! next successful verification.
//!
//! Every key-derivation call holds one of four process-wide permits and runs
//! off the async workers, and raw input above 1024 bytes is refused before
//! any normalization or derivation, so password work stays bounded.

use std::net::IpAddr;
use std::sync::LazyLock;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher as _, PasswordVerifier as _, SaltString};
use argon2::{Argon2, Params};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use tokio::sync::{Semaphore, SemaphorePermit};
use unicode_normalization::UnicodeNormalization as _;
use uuid::Uuid;
use wyrd_runtime::Permission;
use wyrd_spec::auth::{
    BrowserCredential, INVITATION_RECIPIENTS_MAX, PasswordChangeRequest, PasswordLoginRequest,
    PasswordResetRequest, PasswordSignupRequest, ScopedRoleAssignment, SecretBearer, Sha256Hex,
};
use wyrd_spec::error::WyrdError;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::owner_invitations::activate_reserved_tenant;
use wyrd_sql::queries::auth::{
    AttemptScope, BrowserSessionAuthority, InvitationRow, PasswordResetRow, SubjectColumns,
    attempt_refusal, consume_invitation, consume_password_reset, insert_invitation,
    insert_local_user, insert_password_reset, local_credential_by_username,
    local_credential_for_update, record_attempt_failure, reissue_invitation, set_password_hash,
    verified_contact_for_update,
};

use crate::browser_sessions::{
    BrowserSession, BrowserSessions, CreatedBrowserSession, create_session, random_secret,
    session_invalid,
};
use crate::error::store_error;
use crate::issuance::TenantGrant;
use crate::mail::{ApplicationMail, EmailAddress};
use crate::roles::{bind_assignments, validate_assignments};

/// Largest raw password or code input accepted, in bytes, before any costly
/// processing.
pub const PASSWORD_INPUT_MAX_BYTES: usize = 1024;

/// Fewest characters in a new password, after NFC normalization.
pub const PASSWORD_MIN_CHARS: usize = 15;

/// Most characters in a new password, after NFC normalization.
pub const PASSWORD_MAX_CHARS: usize = 128;

/// Concurrent key-derivation operations allowed per process.
const KDF_PERMITS: usize = 4;

/// The process-wide key-derivation permits.
static KDF: Semaphore = Semaphore::const_new(KDF_PERMITS);

/// The bundled common-password list, one lowercase NFC entry per line, sorted.
static COMMON_PASSWORDS: &str = include_str!("common_passwords.txt");

/// A verifier of a random secret no one holds, checked when a username has no
/// usable local credential so that refusal costs one derivation either way.
static DUMMY_VERIFIER: LazyLock<String> = LazyLock::new(|| {
    hash_now(&random_secret())
        .expect("baseline Argon2id derivation of a 43-byte secret cannot fail")
});

/// The common-password entries, in the list's sorted order.
static COMMON: LazyLock<Vec<&'static str>> = LazyLock::new(|| COMMON_PASSWORDS.lines().collect());

/// The canonical form of a tenant-local username: surrounding whitespace
/// trimmed and ASCII lowercased, then 3–64 characters, the first a letter or
/// digit and the rest letters, digits, `.`, `_` or `-`.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for any other value.
pub fn canonical_username(raw: &str) -> Result<String, WyrdError> {
    let name = raw.trim().to_ascii_lowercase();
    let mut chars = name.chars();
    let valid = (3..=64).contains(&name.len())
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(name)
    } else {
        Err(WyrdError::Validation {
            message: "username must be 3-64 characters: a letter or digit, then letters, \
                      digits, '.', '_' or '-'"
                .to_owned(),
            details: json!({ "field": "username" }),
        })
    }
}

/// The NFC form of a presented password, refused above
/// [`PASSWORD_INPUT_MAX_BYTES`] raw bytes before normalization. No policy is
/// applied: a presented current password is only compared.
///
/// # Errors
/// Returns `oversize` for an oversized input.
fn normalized(
    raw: &SecretString,
    oversize: impl FnOnce() -> WyrdError,
) -> Result<SecretString, WyrdError> {
    let raw = raw.expose_secret();
    if raw.len() > PASSWORD_INPUT_MAX_BYTES {
        return Err(oversize());
    }
    Ok(SecretString::from(raw.nfc().collect::<String>()))
}

/// The NFC form of a password presented for comparison.
///
/// # Errors
/// Returns [`WyrdError::PasswordInvalid`] for an input over
/// [`PASSWORD_INPUT_MAX_BYTES`].
pub fn presented_password(raw: &SecretString) -> Result<SecretString, WyrdError> {
    normalized(raw, password_invalid)
}

/// The NFC form of a new password that satisfies the policy.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming `field` for an oversized,
/// too short or too long, control-character or common password.
pub fn new_password(raw: &SecretString, field: &str) -> Result<SecretString, WyrdError> {
    let refuse = |message: &str| WyrdError::Validation {
        message: message.to_owned(),
        details: json!({ "field": field }),
    };
    let password = normalized(raw, || refuse("password is longer than 1024 bytes"))?;
    let text = password.expose_secret();
    let chars = text.chars().count();
    if !(PASSWORD_MIN_CHARS..=PASSWORD_MAX_CHARS).contains(&chars) {
        return Err(refuse("password must be 15-128 characters"));
    }
    if text.chars().any(char::is_control) {
        return Err(refuse("password must not contain control characters"));
    }
    if is_common(text) {
        return Err(refuse(
            "password is too common; choose a less predictable one",
        ));
    }
    Ok(password)
}

/// Whether `password` appears in the bundled common-password list.
fn is_common(password: &str) -> bool {
    COMMON
        .binary_search(&password.to_lowercase().as_str())
        .is_ok()
}

/// A fresh Argon2id PHC verifier for an already admitted password.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when derivation fails.
pub async fn hash_password(password: SecretString) -> Result<String, WyrdError> {
    bounded(move || hash_now(password.expose_secret())).await?
}

/// The outcome of checking a presented password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordCheck {
    /// The password does not match, or there was no usable verifier.
    Refused,
    /// The password matches; `rehash` carries a replacement verifier when the
    /// stored one uses older parameters.
    Matched {
        /// Replacement verifier at the current parameters, when needed.
        rehash: Option<String>,
    },
}

/// Check `password` against `verifier`, or against a dummy verifier when
/// there is none, so an unknown user costs the same derivation, on the
/// already acquired `permit`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when derivation cannot run.
///
/// # Panics
/// Never in practice: only the dummy verifier's one-time derivation of a
/// random secret uses `expect`, and baseline derivation cannot fail.
async fn check_password(
    permit: SemaphorePermit<'static>,
    password: SecretString,
    verifier: Option<String>,
) -> Result<PasswordCheck, WyrdError> {
    run(permit, move || {
        let known = verifier.is_some();
        let stored = verifier.unwrap_or_else(|| DUMMY_VERIFIER.clone());
        let Ok(parsed) = PasswordHash::new(&stored) else {
            return Ok(PasswordCheck::Refused);
        };
        let matched = Argon2::default()
            .verify_password(password.expose_secret().as_bytes(), &parsed)
            .is_ok();
        if !(known && matched) {
            return Ok(PasswordCheck::Refused);
        }
        let current = parsed.algorithm == argon2::Algorithm::Argon2id.ident()
            && Params::try_from(&parsed).is_ok_and(|params| {
                let baseline = Params::default();
                (params.m_cost(), params.t_cost(), params.p_cost())
                    == (baseline.m_cost(), baseline.t_cost(), baseline.p_cost())
            });
        let rehash = if current {
            None
        } else {
            Some(hash_now(password.expose_secret())?)
        };
        Ok(PasswordCheck::Matched { rehash })
    })
    .await?
}

/// Whether `password` matches `verifier`, costing one bounded derivation
/// against a dummy verifier when there is none, so an unknown account and a
/// wrong password cost the same.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when derivation cannot run.
pub(crate) async fn password_matches(
    password: SecretString,
    verifier: Option<String>,
) -> Result<bool, WyrdError> {
    let check = check_password(capacity().await?, password, verifier).await?;
    Ok(matches!(check, PasswordCheck::Matched { .. }))
}

/// Run one derivation under a process permit on the blocking pool.
///
/// The permit moves into the blocking job, so a cancelled caller (a request
/// timeout drops its future) cannot free capacity while the derivation still
/// runs.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the permit or blocking task fails.
async fn bounded<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, WyrdError> {
    run(capacity().await?, work).await
}

/// Wait for one process derivation permit.
///
/// Password checks take the permit before their admission read, so a
/// comparison that queued here is admitted against the failure windows as
/// they are when it may actually run.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the semaphore is closed.
async fn capacity() -> Result<SemaphorePermit<'static>, WyrdError> {
    KDF.acquire().await.map_err(|_| kdf_failed())
}

/// Run `work` on the blocking pool, holding `permit` until it finishes.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the blocking task fails.
async fn run<T: Send + 'static>(
    permit: SemaphorePermit<'static>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, WyrdError> {
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| kdf_failed())
}

/// Derive a PHC verifier synchronously.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when derivation fails.
fn hash_now(password: &str) -> Result<String, WyrdError> {
    Argon2::default()
        .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
        .map(|hash| hash.to_string())
        .map_err(|_| kdf_failed())
}

/// The internal failure of password derivation.
fn kdf_failed() -> WyrdError {
    WyrdError::Internal {
        message: "password derivation failed".to_owned(),
        details: json!({}),
    }
}

/// The one public refusal for any unusable username/password pair.
#[must_use]
pub fn password_invalid() -> WyrdError {
    WyrdError::PasswordInvalid {
        message: "username or password not accepted".to_owned(),
        details: json!({}),
    }
}

/// Failures admitted per tenant and canonical username in one window.
const ACCOUNT_ATTEMPTS: i32 = 10;

/// Failures admitted per tenant and connection source in one window.
const SOURCE_ATTEMPTS: i32 = 100;

/// Length of an encoded one-time code: 32 random bytes, unpadded base64url.
const ONE_TIME_CODE_CHARS: usize = 43;

/// The SHA-256 of a well-formed one-time code, which names its row.
///
/// # Errors
/// Returns [`WyrdError::OneTimeCodeInvalid`] for any value that is not 43
/// base64url characters, before any lookup or derivation.
pub(crate) fn code_hash(code: &SecretBearer) -> Result<Sha256Hex, WyrdError> {
    let code = code.expose();
    let well_formed = code.len() == ONE_TIME_CODE_CHARS
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if well_formed {
        Ok(Sha256Hex::digest(code.as_bytes()))
    } else {
        Err(one_time_code_invalid())
    }
}

/// The one refusal for an unusable invitation or reset code.
fn one_time_code_invalid() -> WyrdError {
    WyrdError::OneTimeCodeInvalid {
        message: "the code is not valid; ask the tenant operator for a new one".to_owned(),
        details: json!({}),
    }
}

/// Map a local-User insert failure: a taken username is a validation refusal.
fn enrollment_error(error: sqlx::Error) -> WyrdError {
    match &error {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            WyrdError::Validation {
                message: "that username is already taken in this tenant".to_owned(),
                details: json!({ "field": "username" }),
            }
        }
        _ => store_error(error),
    }
}

/// Create an active local User named by the canonical `username` with the
/// verifier of `password`, holding direct bindings for `assignments`, on
/// `conn`; returns the new User id.
///
/// The administrator's direct creation path. The caller owns authority for
/// the grants and commits `conn`.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a taken username or an empty,
/// missing, invalid or inapplicable assignment, and
/// [`WyrdError::AuthVerifyUnavailable`] when the store fails.
pub async fn create_local_user(
    conn: &mut TenantConn<'_>,
    username: &str,
    verifier: &str,
    assignments: &[ScopedRoleAssignment],
) -> Result<Uuid, WyrdError> {
    let user_id = Uuid::now_v7();
    insert_local_user(conn, user_id, username, verifier, None)
        .await
        .map_err(enrollment_error)?;
    bind_assignments(conn, user_subject(user_id), assignments).await?;
    Ok(user_id)
}

/// The binding subject columns of User `id`.
fn user_subject(id: Uuid) -> SubjectColumns {
    SubjectColumns {
        user_id: Some(id),
        ..SubjectColumns::default()
    }
}

/// Whether `address` is a plausible bare email address: at most 254 bytes, a
/// non-empty local part and a dotted domain, without whitespace, control
/// characters or display-name punctuation.
#[must_use]
pub fn is_email_address(address: &str) -> bool {
    address.len() <= 254
        && address.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && !domain.contains('@')
                && domain.split('.').count() > 1
                && domain.split('.').all(|label| !label.is_empty())
        })
        && !address
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "<>,;:\\\"()[]".contains(c))
}

/// The trimmed invitation `recipients`, refused as a whole unless there are 1
/// to [`INVITATION_RECIPIENTS_MAX`] distinct plausible email addresses.
///
/// An address only names whom an invitation is for and where it is emailed,
/// so the check is a shape check: one `@` between a nonempty local part and a
/// dotted domain, at most 254 characters, with no whitespace, control
/// characters or SMTP-header punctuation. Repeats compare case-insensitively.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming the first unusable entry.
pub fn invitation_recipients(recipients: &[String]) -> Result<Vec<String>, WyrdError> {
    let refuse = |message: String| WyrdError::Validation {
        message,
        details: json!({ "field": "recipients" }),
    };
    if recipients.is_empty() || recipients.len() > INVITATION_RECIPIENTS_MAX {
        return Err(refuse(format!(
            "invite 1 to {INVITATION_RECIPIENTS_MAX} recipients per request"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    recipients
        .iter()
        .map(|raw| {
            let address = raw.trim();
            if !is_email_address(address) {
                return Err(refuse(format!("{address:?} is not an email address")));
            }
            if !seen.insert(address.to_ascii_lowercase()) {
                return Err(refuse(format!("{address:?} is listed more than once")));
            }
            Ok(address.to_owned())
        })
        .collect()
}

/// Record one one-use enrollment invitation per recipient for the scoped
/// `assignments`, issued by `issuer`, on `conn`; returns each with its code,
/// shown once, in recipient order.
///
/// Recipients come from [`invitation_recipients`]. Every assignment is
/// validated as enrollment will bind it, and enrollment revalidates them
/// against current roles and the issuer's current authority. The caller has
/// authorized the issuer and commits.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for an empty list or a missing,
/// invalid or inapplicable assignment, and
/// [`WyrdError::AuthVerifyUnavailable`] when the store fails.
pub async fn issue_invitations(
    conn: &mut TenantConn<'_>,
    issuer: Uuid,
    recipients: &[String],
    assignments: &[ScopedRoleAssignment],
) -> Result<Vec<(InvitationRow, SecretBearer)>, WyrdError> {
    validate_assignments(conn, assignments).await?;
    let mut issued = Vec::with_capacity(recipients.len());
    for recipient in recipients {
        let (code, digest) = enrollment_code();
        let row = insert_invitation(
            conn,
            Uuid::now_v7(),
            &digest,
            issuer,
            recipient,
            assignments,
        )
        .await
        .map_err(store_error)?;
        issued.push((row, code));
    }
    Ok(issued)
}

/// A fresh one-time enrollment code, shown once, and the digest that names it.
#[must_use]
pub fn enrollment_code() -> (SecretBearer, Sha256Hex) {
    let code = SecretBearer::new(random_secret());
    let digest = Sha256Hex::digest(code.expose().as_bytes());
    (code, digest)
}

/// Replace the code of the pending invitation `id` on `conn`, voiding its
/// previous link; returns it with the new code, shown once. `None` when it
/// was consumed, revoked, purged or never existed. The caller has authorized
/// the issuer and commits.
///
/// # Errors
/// Returns [`WyrdError::AuthVerifyUnavailable`] when the store fails.
pub async fn reissue(
    conn: &mut TenantConn<'_>,
    id: Uuid,
) -> Result<Option<(InvitationRow, SecretBearer)>, WyrdError> {
    let (code, digest) = enrollment_code();
    let row = reissue_invitation(conn, id, &digest)
        .await
        .map_err(store_error)?;
    Ok(row.map(|row| (row, code)))
}

/// Record a one-use password reset for the local User `user_id`, issued by
/// `issuer`, on `conn`; returns it with its code, shown once. `None` when the
/// id names no local password User, so a reset never adds a password.
///
/// A code to mail to the User's verified contact passes that contact's
/// `contact_revision`: it replaces the User's earlier mailed codes and
/// stops working once the contact is replaced. An operator passes `None`.
///
/// # Errors
/// Returns [`WyrdError::AuthVerifyUnavailable`] when the store fails.
pub async fn issue_password_reset(
    conn: &mut TenantConn<'_>,
    issuer: Uuid,
    user_id: Uuid,
    contact_revision: Option<i64>,
) -> Result<Option<(PasswordResetRow, SecretBearer)>, WyrdError> {
    let Some(user) = local_credential_for_update(conn, user_id)
        .await
        .map_err(store_error)?
    else {
        return Ok(None);
    };
    let code = SecretBearer::new(random_secret());
    let row = insert_password_reset(
        conn,
        Uuid::now_v7(),
        &Sha256Hex::digest(code.expose().as_bytes()),
        user.id,
        user.password_revision,
        issuer,
        contact_revision,
    )
    .await
    .map_err(store_error)?;
    Ok(Some((row, code)))
}

impl BrowserSessions {
    /// Enroll a local User with a one-use invitation and sign the browser in.
    ///
    /// The code's shape, the username and the password policy are checked
    /// before any lookup or derivation. One tenant transaction then creates
    /// the User, consumes the invitation (exactly one of two concurrent
    /// enrollments with a code succeeds), requires its issuer to still hold
    /// tenant administration, grants its Roles and creates the session; any
    /// refusal rolls back the whole enrollment, so no partial User or grant
    /// remains.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a username or password outside
    /// policy or a taken username, [`WyrdError::OneTimeCodeInvalid`] for an
    /// unknown tenant or an unusable invitation, and
    /// [`WyrdError::AuthVerifyUnavailable`] when the store fails.
    pub async fn password_signup(
        &self,
        request: PasswordSignupRequest,
        request_id: &str,
    ) -> Result<CreatedBrowserSession, WyrdError> {
        let code = code_hash(&request.invitation_code)?;
        let username = canonical_username(&request.username)?;
        let password = new_password(&request.password.into_secret_string(), "password")?;
        let postgres = self.connections.postgres();
        let tenant = postgres
            .resolve_enrollment_slug(&request.tenant)
            .await
            .map_err(store_error)?
            .ok_or_else(one_time_code_invalid)?;
        let verifier = hash_password(password).await?;
        let mut conn = postgres.tenant_conn(tenant).await.map_err(store_error)?;
        let user_id = Uuid::now_v7();
        insert_local_user(&mut conn, user_id, &username, &verifier, None)
            .await
            .map_err(enrollment_error)?;
        self.redeem_invitation(&mut conn, &code, user_id).await?;
        let created = self.password_session(&mut conn, user_id, 0).await?;
        conn.commit().await.map_err(store_error)?;
        self.stage_login(&created.session, request_id);
        Ok(created)
    }

    /// Consume the invitation whose code digest is `code` for the new User
    /// `user_id` on `conn` and grant that User its assignments.
    ///
    /// Exactly one of two concurrent redemptions of a code consumes it. The
    /// invitation's issuer must still hold tenant administration and every
    /// assignment must still apply; otherwise nothing is granted and the
    /// caller must drop `conn` uncommitted, which also discards the User.
    ///
    /// The invitation of a reserved tenant's first administrator was issued
    /// by a platform principal instead. Redeeming it activates the tenant in
    /// the same transaction, provided that principal is still active and may
    /// still create tenants.
    ///
    /// # Errors
    /// Returns [`WyrdError::OneTimeCodeInvalid`] for an unknown, spent,
    /// revoked, superseded or expired invitation, a former issuer, or an
    /// inapplicable assignment, and [`WyrdError::AuthVerifyUnavailable`] when
    /// the store fails.
    pub(crate) async fn redeem_invitation(
        &self,
        conn: &mut TenantConn<'_>,
        code: &Sha256Hex,
        user_id: Uuid,
    ) -> Result<(), WyrdError> {
        let invitation = consume_invitation(conn, code, user_id)
            .await
            .map_err(store_error)?
            .ok_or_else(one_time_code_invalid)?;
        let authorized = if let Some(attempt) = invitation.owner_attempt_id {
            activate_reserved_tenant(conn, attempt)
                .await
                .map_err(store_error)?
        } else {
            self.issuer
                .current_permissions(conn, invitation.issuer_principal_id)
                .await?
                .is_some_and(|held| held.contains(&Permission::wildcard()))
        };
        if !authorized {
            tracing::info!("invitation issuer no longer holds the authority it was issued under");
            return Err(one_time_code_invalid());
        }
        bind_assignments(conn, user_subject(user_id), &invitation.assignments.0)
            .await
            .map_err(|_| one_time_code_invalid())
    }

    /// Sign a local User in with username and password.
    ///
    /// The tenant's account and source windows are checked once derivation
    /// capacity is held, immediately before the comparison; an unknown tenant, malformed or unknown username, missing
    /// local credential, inactive User and wrong password all cost one
    /// derivation and give the one [`WyrdError::PasswordInvalid`] refusal,
    /// and each counts one failure in both windows. The admission read and
    /// the session write run in separate transactions around the derivation,
    /// so no pooled connection waits on password work; the session is
    /// created only when the credential revision is still the one verified.
    ///
    /// # Errors
    /// Returns [`WyrdError::PasswordInvalid`] for any refusal above,
    /// [`WyrdError::PasswordAttempts`] while a window is exhausted, and
    /// [`WyrdError::AuthVerifyUnavailable`] when the store fails.
    pub async fn password_login(
        &self,
        request: PasswordLoginRequest,
        source: Option<IpAddr>,
        request_id: &str,
    ) -> Result<CreatedBrowserSession, WyrdError> {
        let password = presented_password(&request.password.into_secret_string())?;
        let postgres = self.connections.postgres();
        let Some(tenant) = postgres
            .resolve_tenant_slug(&request.tenant)
            .await
            .map_err(store_error)?
        else {
            check_password(capacity().await?, password, None).await?;
            return Err(password_invalid());
        };
        let username = canonical_username(&request.username).unwrap_or_default();
        let windows = Windows::new(&username, source);
        let permit = capacity().await?;
        let stored = {
            let mut conn = postgres.tenant_conn(tenant).await.map_err(store_error)?;
            windows.admit(&mut conn).await?;
            let stored = local_credential_by_username(&mut conn, &username)
                .await
                .map_err(store_error)?
                .filter(|row| row.status == "active");
            conn.commit().await.map_err(store_error)?;
            stored
        };
        let check = check_password(
            permit,
            password,
            stored.as_ref().map(|row| row.password_hash.clone()),
        )
        .await?;
        let mut conn = postgres.tenant_conn(tenant).await.map_err(store_error)?;
        let (PasswordCheck::Matched { rehash }, Some(stored)) = (check, stored) else {
            return Err(windows.refuse(conn).await);
        };
        let current = local_credential_for_update(&mut conn, stored.id)
            .await
            .map_err(store_error)?
            .filter(|row| row.password_revision == stored.password_revision);
        if current.is_none() {
            return Err(windows.refuse(conn).await);
        }
        if let Some(rehash) = rehash {
            set_password_hash(&mut conn, stored.id, &rehash, false)
                .await
                .map_err(store_error)?;
        }
        let created = self
            .password_session(&mut conn, stored.id, stored.password_revision)
            .await?;
        conn.commit().await.map_err(store_error)?;
        self.stage_login(&created.session, request_id);
        Ok(created)
    }

    /// Change the signed-in local User's password after verifying the
    /// current one.
    ///
    /// The session must be a password session of `request.tenant`'s tenant.
    /// The current password is rate-limited as a login is; the new password
    /// must satisfy the policy. Success advances the password revision, so
    /// every local session of the User — this one included — stops
    /// resolving and every outstanding reset code is spent; API keys are
    /// untouched.
    ///
    /// # Errors
    /// Returns [`WyrdError::InvalidToken`] for a session of another tenant or
    /// another kind, [`WyrdError::Validation`] for a new password outside
    /// policy, [`WyrdError::PasswordInvalid`] for a wrong current password,
    /// [`WyrdError::PasswordAttempts`] while a window is exhausted, and
    /// [`WyrdError::AuthVerifyUnavailable`] when the store fails.
    pub async fn password_change(
        &self,
        session: &BrowserSession,
        request: PasswordChangeRequest,
        source: Option<IpAddr>,
    ) -> Result<(), WyrdError> {
        let principal = &session.verified.principal;
        let postgres = self.connections.postgres();
        let routed = postgres
            .resolve_tenant_slug(&request.tenant)
            .await
            .map_err(store_error)?;
        if session.credential != BrowserCredential::Password || routed != Some(principal.tenant_id)
        {
            return Err(session_invalid());
        }
        let current = presented_password(&request.current_password.into_secret_string())?;
        let replacement = new_password(&request.new_password.into_secret_string(), "new_password")?;
        let user_id = principal.id.as_uuid();
        let permit = capacity().await?;
        let stored = {
            let mut conn = postgres
                .tenant_conn(principal.tenant_id)
                .await
                .map_err(store_error)?;
            let stored = local_credential_for_update(&mut conn, user_id)
                .await
                .map_err(store_error)?
                .ok_or_else(session_invalid)?;
            Windows::new(&stored.username, source)
                .admit(&mut conn)
                .await?;
            conn.commit().await.map_err(store_error)?;
            stored
        };
        let windows = Windows::new(&stored.username, source);
        let check = check_password(permit, current, Some(stored.password_hash.clone())).await?;
        let mut conn = postgres
            .tenant_conn(principal.tenant_id)
            .await
            .map_err(store_error)?;
        if check == PasswordCheck::Refused {
            return Err(windows.refuse(conn).await);
        }
        let verifier = hash_password(replacement).await?;
        let unchanged = local_credential_for_update(&mut conn, user_id)
            .await
            .map_err(store_error)?
            .is_some_and(|row| row.password_revision == stored.password_revision);
        if !unchanged {
            return Err(session_invalid());
        }
        set_password_hash(&mut conn, user_id, &verifier, true)
            .await
            .map_err(store_error)?;
        conn.commit().await.map_err(store_error)
    }

    /// Set a local User's password with a one-use reset code, operator-issued
    /// or mailed to the User's verified contact.
    ///
    /// The code is checked for shape and the new password for policy before
    /// any lookup or derivation. One transaction then consumes the code and
    /// requires it to name an active local User whose password revision is
    /// still the one it was issued at, and a mailed code's contact revision to
    /// be the User's current one; success advances the password revision,
    /// ending every local session and CLI renewal and spending every other
    /// reset code, and leaves API keys alone. Reset never signs the browser
    /// in. After the commit the User's verified contact, if any, is told
    /// through `mail`; a notice that cannot be sent is logged and changes
    /// nothing.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a new password outside policy,
    /// [`WyrdError::OneTimeCodeInvalid`] for an unknown tenant or an unusable
    /// code, and [`WyrdError::AuthVerifyUnavailable`] when the store fails.
    pub async fn password_reset(
        &self,
        request: PasswordResetRequest,
        mail: Option<&ApplicationMail>,
    ) -> Result<(), WyrdError> {
        let code = code_hash(&request.reset_code)?;
        let replacement = new_password(&request.new_password.into_secret_string(), "new_password")?;
        let postgres = self.connections.postgres();
        let tenant = postgres
            .resolve_tenant_slug(&request.tenant)
            .await
            .map_err(store_error)?
            .ok_or_else(one_time_code_invalid)?;
        let verifier = hash_password(replacement).await?;
        let mut conn = postgres.tenant_conn(tenant).await.map_err(store_error)?;
        let reset = consume_password_reset(&mut conn, &code)
            .await
            .map_err(store_error)?
            .ok_or_else(one_time_code_invalid)?;
        let current = local_credential_for_update(&mut conn, reset.user_id)
            .await
            .map_err(store_error)?
            .is_some_and(|row| {
                row.status == "active" && row.password_revision == reset.password_revision
            });
        if !current {
            return Err(one_time_code_invalid());
        }
        let contact = verified_contact_for_update(&mut conn, reset.user_id)
            .await
            .map_err(store_error)?;
        if reset
            .contact_revision
            .is_some_and(|bound| contact.as_ref().map(|c| c.revision) != Some(bound))
        {
            return Err(one_time_code_invalid());
        }
        set_password_hash(&mut conn, reset.user_id, &verifier, true)
            .await
            .map_err(store_error)?;
        conn.commit().await.map_err(store_error)?;
        if let (Some(mail), Some(contact)) = (mail, contact)
            && let Ok(to) = EmailAddress::parse(&contact.address, "email")
            && let Err(error) = mail.send_password_reset_done(&to).await
        {
            tracing::warn!(error = %error, "the password reset notice was not sent");
        }
        Ok(())
    }

    /// Create a password session for `user_id` at `revision` on `conn`.
    ///
    /// # Errors
    /// Every [`TenantTokenIssuer::verify`] refusal, and
    /// [`WyrdError::AuthVerifyUnavailable`] when the insert fails.
    async fn password_session(
        &self,
        conn: &mut TenantConn<'_>,
        user_id: Uuid,
        revision: i64,
    ) -> Result<CreatedBrowserSession, WyrdError> {
        let verified = self
            .issuer
            .verify_sign_in(conn, user_id, TenantGrant::PasswordLogin)
            .await?;
        create_session(conn, verified, BrowserSessionAuthority::Password(revision)).await
    }
}

/// The two failure windows one password verification is admitted under.
struct Windows {
    /// The canonical username, empty for a malformed one.
    account: String,
    /// The connection's peer address, when known.
    source: Option<String>,
}

impl Windows {
    /// The windows for `username` from `source`.
    /// `source` is the request's trusted source, keyed as every per-source
    /// window keys it.
    fn new(username: &str, source: Option<IpAddr>) -> Self {
        Self {
            account: if username.is_empty() {
                "-".to_owned()
            } else {
                username.to_owned()
            },
            source: source.map(crate::admission::source_key),
        }
    }

    /// Refuse when either window is exhausted, with the longer wait.
    ///
    /// # Errors
    /// Returns [`WyrdError::PasswordAttempts`] with `retry_after_seconds`, and
    /// [`WyrdError::AuthVerifyUnavailable`] when the read fails.
    async fn admit(&self, conn: &mut TenantConn<'_>) -> Result<(), WyrdError> {
        let mut wait =
            attempt_refusal(conn, AttemptScope::Account, &self.account, ACCOUNT_ATTEMPTS)
                .await
                .map_err(store_error)?;
        if let Some(source) = &self.source {
            let source_wait = attempt_refusal(conn, AttemptScope::Source, source, SOURCE_ATTEMPTS)
                .await
                .map_err(store_error)?;
            wait = wait.max(source_wait);
        }
        match wait {
            None => Ok(()),
            Some(wait) => Err(WyrdError::PasswordAttempts {
                message: "too many password attempts; wait before retrying".to_owned(),
                details: json!({ "retry_after_seconds": wait.as_secs() }),
            }),
        }
    }

    /// Count one failure in both windows on `conn`, commit it, and return the
    /// public refusal.
    async fn refuse(&self, mut conn: TenantConn<'_>) -> WyrdError {
        let mut recorded =
            record_attempt_failure(&mut conn, AttemptScope::Account, &self.account).await;
        if let (Ok(()), Some(source)) = (&recorded, &self.source) {
            recorded = record_attempt_failure(&mut conn, AttemptScope::Source, source).await;
        }
        match recorded {
            Ok(()) => match conn.commit().await {
                Ok(()) => password_invalid(),
                Err(error) => store_error(error),
            },
            Err(error) => store_error(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use secrecy::{ExposeSecret as _, SecretString};
    use wyrd_spec::error::WyrdError;

    use super::{
        KDF, KDF_PERMITS, PasswordCheck, bounded, canonical_username, capacity, check_password,
        hash_password, invitation_recipients, new_password,
    };

    /// Recipient lists are trimmed and refused as a whole for an empty or
    /// oversized list, a repeat in any case, or an entry that cannot be an
    /// email address or would break an SMTP header.
    ///
    /// # Panics
    /// Panics when a list is accepted or refused wrongly.
    #[test]
    fn invitation_recipients_are_distinct_addresses() {
        let list = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            invitation_recipients(&list(&[" ada@example.test ", "b.c+d@mail.example.org"]))
                .expect("valid"),
            list(&["ada@example.test", "b.c+d@mail.example.org"])
        );
        let too_many: Vec<String> = (0..=100).map(|n| format!("p{n}@example.test")).collect();
        for refused in [
            list(&[]),
            too_many,
            list(&["ada@example.test", "ADA@example.test"]),
            list(&["no-at-sign"]),
            list(&["@example.test"]),
            list(&["ada@localhost"]),
            list(&["ada@example..test"]),
            list(&["a@b@example.test"]),
            list(&["ada lovelace@example.test"]),
            list(&["ada@example.test\r\nBcc: x@example.test"]),
            list(&["Ada <ada@example.test>"]),
        ] {
            assert!(
                matches!(
                    invitation_recipients(&refused),
                    Err(WyrdError::Validation { .. })
                ),
                "{refused:?}"
            );
        }
    }

    /// Cancelling the callers of running derivations keeps their capacity held
    /// until the derivations themselves finish.
    ///
    /// # Panics
    /// Panics when a job fails to start or finish, or capacity is freed early.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_callers_keep_derivation_capacity() {
        let (started, starts) = std::sync::mpsc::channel();
        let mut releases = Vec::new();
        let mut callers = Vec::new();
        for _ in 0..KDF_PERMITS {
            let (release, wait) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            let started = started.clone();
            callers.push(tokio::spawn(bounded(move || {
                started.send(()).expect("test receives starts");
                wait.recv().expect("test releases the job");
            })));
        }
        for _ in 0..KDF_PERMITS {
            starts.recv().expect("job starts");
        }
        for caller in callers {
            caller.abort();
            assert!(
                caller
                    .await
                    .expect_err("caller is cancelled")
                    .is_cancelled()
            );
        }
        assert_eq!(
            KDF.available_permits(),
            0,
            "cancelled callers freed capacity"
        );

        let fifth = started.clone();
        let queued = tokio::spawn(bounded(move || {
            fifth.send(()).expect("test receives starts");
        }));
        assert!(
            starts.try_recv().is_err(),
            "a fifth job started beside four"
        );
        releases
            .pop()
            .expect("one job")
            .send(())
            .expect("job waits");
        starts
            .recv()
            .expect("the fifth job starts once one finishes");
        queued.await.expect("fifth caller").expect("fifth job");
        for release in releases {
            release.send(()).expect("job waits");
        }
    }

    /// Usernames trim and lowercase, and keep only the canonical handle shape.
    ///
    /// # Panics
    /// Panics when a valid handle is refused or an invalid one accepted.
    #[test]
    fn usernames_canonicalize_or_refuse() {
        assert_eq!(canonical_username("  Dev.User_1 ").unwrap(), "dev.user_1");
        for bad in ["ab", "-dev", "dév", "a b c", &"a".repeat(65)] {
            assert!(canonical_username(bad).is_err(), "{bad} accepted");
        }
    }

    /// New passwords are NFC, length-bounded, control-free and uncommon.
    ///
    /// # Panics
    /// Panics when a valid password is refused or an invalid one accepted.
    #[test]
    fn new_passwords_follow_the_policy() {
        let ok = |raw: &str| new_password(&SecretString::from(raw.to_owned()), "password");
        // "e" + combining acute normalizes to one character.
        let composed = ok("Tr0ub4dor & e\u{301}xtra").unwrap();
        assert!(composed.expose_secret().contains('\u{e9}'));
        assert!(ok("Correct Horse Battery").is_ok());
        assert!(ok("amber kestrel94").is_ok());
        assert!(ok(&"\u{436}".repeat(128)).is_ok());
        for bad in [
            "short",
            "amber kestrel9",
            "amber kestrel\u{65}\u{301}",
            &"x".repeat(129),
            "fifteen chars\u{7}ok",
            "Password123456789",
            &"y".repeat(1025),
        ] {
            assert!(
                matches!(ok(bad), Err(WyrdError::Validation { .. })),
                "{bad:?} accepted"
            );
        }
    }

    /// A verifier matches only its password and needs no rehash at baseline.
    ///
    /// # Panics
    /// Panics when hashing fails or a verifier matches the wrong password.
    #[tokio::test]
    async fn verifiers_match_only_their_password() {
        let password = SecretString::from("Correct Horse Battery".to_owned());
        let stored = hash_password(password.clone()).await.unwrap();
        assert!(stored.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert_eq!(
            check_password(
                capacity().await.unwrap(),
                password.clone(),
                Some(stored.clone())
            )
            .await
            .unwrap(),
            PasswordCheck::Matched { rehash: None }
        );
        let wrong = SecretString::from("Incorrect Horse Battery".to_owned());
        assert_eq!(
            check_password(capacity().await.unwrap(), wrong, Some(stored))
                .await
                .unwrap(),
            PasswordCheck::Refused
        );
        assert_eq!(
            check_password(capacity().await.unwrap(), password, None)
                .await
                .unwrap(),
            PasswordCheck::Refused
        );
    }
}

/// Password admission against a real tenant store.
#[cfg(test)]
mod pg_tests {
    use std::sync::Arc;

    use secrecy::SecretString;
    use wyrd_auth_issue::IssuingKey;
    use wyrd_auth_oidc::ScreenedHttp;
    use wyrd_auth_verify::Kid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::TenantSlug;
    use wyrd_spec::auth::{PasswordLoginRequest, SecretBearer};
    use wyrd_spec::error::WyrdError;
    use wyrd_sql::queries::auth::{AttemptScope, record_attempt_failure};

    use super::{ACCOUNT_ATTEMPTS, KDF, KDF_PERMITS, create_local_user, hash_password};
    use crate::audit::test_audit::RecordedAudit;
    use crate::browser_sessions::BrowserSessions;
    use crate::connections::HumanConnections;
    use crate::issuance::{TenantTokenIssuer, TokenExchangeSettings};

    /// A login queued behind full derivation capacity is admitted against
    /// the account window as it is when capacity frees, so a window
    /// exhausted while it waited refuses it before any comparison.
    ///
    /// # Panics
    /// Panics when the fixture cannot be seeded or the queued login is not
    /// refused for attempts.
    #[tokio::test(flavor = "multi_thread")]
    async fn queued_logins_see_windows_exhausted_while_waiting() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let verifier = hash_password(SecretString::from("queued-user-password".to_owned()))
            .await
            .expect("verifier derives");
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        crate::seed::seed_builtin_roles_for_tenant(&mut conn, fixture.data_tenant_id())
            .await
            .expect("builtin roles seed");
        create_local_user(
            &mut conn,
            "queued",
            &verifier,
            &[wyrd_spec::auth::ScopedRoleAssignment {
                role: "viewer".to_owned(),
                scope: wyrd_spec::auth::PermissionScope::All,
            }],
        )
        .await
        .expect("user creates");
        conn.commit().await.expect("user commits");
        let audit = RecordedAudit::new();
        let sessions = BrowserSessions::new(
            TenantTokenIssuer::new(
                Arc::new(
                    IssuingKey::from_ed_pem(
                        SecretString::from(
                            "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEID78cHNjuFihX8aWPytQRoR2iUKHVXgdh92bcTcjQTYV\n-----END PRIVATE KEY-----\n",
                        ),
                        Kid::new("k1").expect("kid"),
                        "wyrd",
                    )
                    .expect("key loads"),
                ),
                TokenExchangeSettings::default(),
                Arc::clone(&audit) as _,
            ),
            HumanConnections::new(
                fixture.wyrd_postgres().clone(),
                None,
                ScreenedHttp::allowing_internal(),
                audit,
            ),
        );
        let held = KDF
            .acquire_many(u32::try_from(KDF_PERMITS).expect("permits fit"))
            .await
            .expect("capacity held");
        let tenant = TenantSlug::new(fixture.tenant_slug()).expect("slug is valid");
        let queued = tokio::spawn(async move {
            sessions
                .password_login(
                    PasswordLoginRequest {
                        tenant,
                        username: "queued".to_owned(),
                        password: SecretBearer::new("a-wrong-guess-1234".to_owned()),
                    },
                    None,
                    "queued-request",
                )
                .await
        });
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        for _ in 0..ACCOUNT_ATTEMPTS {
            record_attempt_failure(&mut conn, AttemptScope::Account, "queued")
                .await
                .expect("failure records");
        }
        conn.commit().await.expect("failures commit");
        drop(held);
        match queued.await.expect("login task joins") {
            Err(WyrdError::PasswordAttempts { details, .. }) => {
                assert!(details["retry_after_seconds"].as_u64() > Some(0));
            }
            other => panic!("queued login was not refused for attempts: {other:?}"),
        }
    }
}
