//! Transport-independent error mappings for authentication, authorization,
//! and principal administration.

use std::fmt::Display;

use wyrd_auth::roles::RoleAdminError;
use wyrd_auth::seed::SeedError;
use wyrd_auth_verify::{AuthError, MAX_DELEGATION_DEPTH};
use wyrd_runtime::PermissionDenyReason;
use wyrd_spec::error::WyrdError;
use wyrd_sql::SqlError;

/// Record an internal failure and return the stable public error for it.
///
/// A SQL, session, provider, key-store, cryptographic, or serialization
/// message names the libraries and infrastructure behind the boundary and is
/// useless to the caller, so the cause is traced server-side and the served
/// body carries only the operation that failed. Keeping the cause out of
/// `details` is also what stops wire behavior from tracking the error text of
/// an internal dependency.
pub fn internal_failure(message: &'static str, cause: &dyn Display) -> WyrdError {
    tracing::error!(failure = message, cause = %cause, "request failed internally");
    WyrdError::Internal {
        message: message.to_owned(),
        details: serde_json::json!({}),
    }
}

/// Convert auth verifier failures into stable public Wyrd errors.
#[must_use]
pub fn auth_error_to_wyrd(error: AuthError) -> WyrdError {
    match error {
        AuthError::Jwt(error) => jwt_error_to_wyrd(error),
        AuthError::InvalidToken => {
            invalid_token_with_details("token rejected", serde_json::json!({}))
        }
        AuthError::TokenExpired => WyrdError::TokenExpired {
            message: "token expired".to_owned(),
            details: serde_json::json!({}),
        },
        AuthError::DelegationDepthExceeded => WyrdError::DelegationDepthExceededVerify {
            message: format!(
                "delegation chain exceeds MAX_DELEGATION_DEPTH={MAX_DELEGATION_DEPTH}"
            ),
            details: serde_json::json!({ "max": MAX_DELEGATION_DEPTH }),
        },
        AuthError::BadTokenFormat => {
            bad_token_format("X-Wyrd-Access-Token is not a compact Wyrd JWT")
        }
        AuthError::VerifyUnavailable => WyrdError::AuthVerifyUnavailable {
            message: "auth verify backend unavailable".to_owned(),
            details: serde_json::json!({ "retry_after_seconds": 1 }),
        },
    }
}

fn jwt_error_to_wyrd(error: jsonwebtoken::errors::Error) -> WyrdError {
    use jsonwebtoken::errors::ErrorKind;

    // The specific JWT failure kind is a low-noise oracle for token structure
    // probing. Log it internally; do not surface it on the public wire.
    tracing::debug!(jwt_error = ?error.kind(), "JWT validation failed");

    match error.kind() {
        ErrorKind::ExpiredSignature => WyrdError::TokenExpired {
            message: "token expired".to_owned(),
            details: serde_json::json!({}),
        },
        ErrorKind::Base64(_) | ErrorKind::Json(_) | ErrorKind::Utf8(_) => {
            bad_token_format("token payload is malformed")
        }
        ErrorKind::InvalidSignature
        | ErrorKind::InvalidIssuer
        | ErrorKind::InvalidSubject
        | ErrorKind::InvalidAudience
        | ErrorKind::InvalidAlgorithm
        | ErrorKind::InvalidAlgorithmName => invalid_token_with_details(
            "bearer token signature, issuer, subject, audience, or algorithm invalid",
            serde_json::json!({}),
        ),
        _ => invalid_token_with_details("bearer token rejected", serde_json::json!({})),
    }
}

/// Convert an RBAC denial into a stable public Wyrd error.
#[must_use]
pub fn permission_deny_reason_to_wyrd(reason: PermissionDenyReason) -> WyrdError {
    match reason {
        PermissionDenyReason::Rbac {
            required,
            principal,
        } => {
            let resource = format!("{:?}", required.resource);
            let action = format!("{:?}", required.action);
            WyrdError::PermissionDeniedRbac {
                message: format!("principal {principal} lacks {resource}/{action}"),
                details: serde_json::json!({
                    "required": required,
                    "principal": principal.to_string(),
                }),
            }
        }
    }
}

/// Convert role-admin errors at the handler boundary.
#[must_use]
pub fn role_admin_error_to_wyrd(error: RoleAdminError) -> WyrdError {
    match error {
        RoleAdminError::CannotDeleteBuiltin => WyrdError::PermissionDeniedRbac {
            message: "builtin roles cannot be deleted".to_owned(),
            details: serde_json::json!({ "resource": "roles", "action": "delete" }),
        },
        RoleAdminError::NotFound => WyrdError::NotFound {
            message: "role not found".to_owned(),
            details: serde_json::json!({ "resource": "role" }),
        },
        RoleAdminError::Database(error) => sqlx_error_to_wyrd(error),
    }
}

/// Convert seed errors at the handler boundary.
#[must_use]
pub fn seed_error_to_wyrd(error: SeedError) -> WyrdError {
    match error {
        SeedError::Database(error) => sqlx_error_to_wyrd(error),
        SeedError::Serialize(error) => WyrdError::Internal {
            message: "builtin role permissions failed to serialize".to_owned(),
            details: serde_json::json!({ "source": error.to_string() }),
        },
    }
}

/// Convert SQLx database errors that have public auth/RBAC contract meaning.
#[must_use]
pub fn sqlx_error_to_wyrd(error: sqlx::Error) -> WyrdError {
    if let sqlx::Error::Database(db_error) = &error
        && db_error.code().as_deref() == Some("23514")
        && db_error.constraint() == Some("auth_builtin_role_immutable_name")
    {
        return WyrdError::BuiltinRoleImmutableName {
            message: "builtin role names are immutable".to_owned(),
            details: serde_json::json!({
                "sqlstate": "23514",
                "constraint": "auth_builtin_role_immutable_name",
            }),
        };
    }

    tracing::warn!(error = %error, "database operation failed");
    WyrdError::Internal {
        message: "database operation failed".to_owned(),
        details: serde_json::json!({}),
    }
}

/// Build an invalid-token error with empty details.
#[must_use]
pub fn invalid_token(message: &str) -> WyrdError {
    invalid_token_with_details(message, serde_json::json!({}))
}

/// Build an internal error reporting that signing or verification handles are unconfigured.
#[must_use]
pub fn auth_not_configured() -> WyrdError {
    WyrdError::Internal {
        message: "auth signing or verification handle is not configured".to_owned(),
        details: serde_json::json!({}),
    }
}

/// The refusal of a grant whose tenant store is unavailable; the cause is
/// logged, never returned.
#[must_use]
pub fn store_unavailable(error: SqlError) -> WyrdError {
    tracing::warn!(error = %error, "auth db unavailable");
    WyrdError::AuthVerifyUnavailable {
        message: "auth backend unavailable".to_owned(),
        details: serde_json::json!({}),
    }
}

fn bad_token_format(message: &str) -> WyrdError {
    WyrdError::BadTokenFormat {
        message: message.to_owned(),
        details: serde_json::json!({}),
    }
}

/// The invalid-token error carrying `details` for the caller.
fn invalid_token_with_details(message: &str, details: serde_json::Value) -> WyrdError {
    WyrdError::InvalidToken {
        message: message.to_owned(),
        details,
    }
}
