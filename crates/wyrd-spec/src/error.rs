//! Stable Wyrd error hierarchy and error-code helpers.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::error::derive::WyrdError as WyrdErrorMeta;

/// Proc-macro re-export for Wyrd-coded error enums.
pub mod derive {
    pub use wyrd_error_derive::WyrdError;
}

/// RFC 9457 problem value emitted by every public Wyrd error boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct WyrdProblem {
    /// Problem type URI.
    #[serde(rename = "type")]
    pub r#type: String,
    /// Short problem title.
    pub title: String,
    /// HTTP status.
    pub status: u16,
    /// Human-readable problem detail.
    pub detail: String,
    /// Stable Wyrd error code.
    pub code: String,
    /// Structured machine-readable details.
    pub details: serde_json::Value,
    /// Remediation guidance.
    pub remediation: String,
}

/// Public storage error catalog.
pub mod storage {
    use serde::{Deserialize, Serialize};
    use thiserror::Error;

    use crate::error::derive::WyrdError;

    /// Wire-stable storage errors returned by Wyrd storage surfaces.
    #[derive(Debug, Clone, Error, Serialize, Deserialize, schemars::JsonSchema, WyrdError)]
    #[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
    #[serde(tag = "variant", content = "data", rename_all = "snake_case")]
    pub enum WyrdStorageError {
        /// Tenant-scoped storage path validation failed.
        #[error("tenant path validation rejected upload: {detail}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_TENANT_PATH_MISMATCH",
            status = 400,
            title = "Tenant path validation rejected upload init",
            remediation = "Ensure relative_path contains no `..`, no leading `/`, and only [A-Za-z0-9._-] characters."
        )]
        TenantPathMismatch {
            /// Safe validation detail.
            detail: String,
        },
        /// Artifact exceeded backend capacity.
        #[error("artifact size {actual} exceeds backend limit {limit}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_ARTIFACT_TOO_LARGE",
            status = 400,
            title = "Artifact size exceeds backend capacity",
            remediation = "Split the artifact into multiple cards or use a backend with higher per-object limits."
        )]
        ArtifactTooLarge {
            /// Requested artifact size.
            actual: u64,
            /// Backend size limit.
            limit: u64,
        },
        /// Expected SHA-256 failed base64 or length validation.
        #[error("expected_sha256 is not a valid base64 SHA-256: {detail}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_SHA256_INVALID",
            status = 400,
            title = "Invalid SHA-256 in upload init",
            remediation = "Recompute SHA-256 of the artifact and base64-encode the 32-byte digest."
        )]
        Sha256Invalid {
            /// Safe validation detail.
            detail: String,
        },
        /// Expected byte size failed validation.
        #[error("expected_size_bytes is invalid: {0}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_SIZE_INVALID",
            status = 400,
            title = "Invalid expected_size_bytes",
            remediation = "Pass a u64 byte length that matches the actual file size."
        )]
        SizeInvalid(u64),
        /// Stored SHA-256 did not match the expected digest.
        #[error("sha256 mismatch: expected {expected}, computed {actual}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_SHA256_MISMATCH",
            status = 400,
            title = "Stored object SHA-256 does not match expected_sha256",
            remediation = "Recompute the SHA-256 of the artifact bytes and retry."
        )]
        Sha256Mismatch {
            /// Expected base64 SHA-256.
            expected: String,
            /// Actual base64 SHA-256.
            actual: String,
        },
        /// Stored byte size did not match the expected size.
        #[error("size mismatch: expected {expected}, stored {actual}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_SIZE_MISMATCH",
            status = 400,
            title = "Stored object byte length does not match expected_size_bytes",
            remediation = "Verify the file size you reported in upload_init matches the bytes you uploaded."
        )]
        SizeMismatch {
            /// Expected bytes.
            expected: u64,
            /// Actual bytes.
            actual: u64,
        },
        /// Upload id failed parsing or protocol validation.
        #[error("invalid upload_id: {reason}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_INVALID_UPLOAD_ID",
            status = 400,
            title = "Upload id not recognised",
            remediation = "Use the upload_id returned by POST /v1/tenants/{tenantKey}/cards/upload/init."
        )]
        InvalidUploadId {
            /// Safe validation reason.
            reason: String,
        },
        /// Source URI failed backend parsing.
        #[error("invalid source uri: {detail}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_INVALID_URI",
            status = 400,
            title = "Source URI failed to parse",
            remediation = "Pass an absolute URI with a scheme and authority recognised by the configured backend."
        )]
        InvalidUri {
            /// Safe validation detail.
            detail: String,
        },
        /// Source URI tenant prefix was not a valid tenant id.
        #[error("source uri tenant prefix invalid: {detail}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_400_TENANT_PREFIX_INVALID",
            status = 400,
            title = "Source URI tenant prefix is not a UUIDv7",
            remediation = "Object URIs must start with the caller's data_tenant_id."
        )]
        TenantPrefixInvalid {
            /// Safe validation detail.
            detail: String,
        },
        /// Upload or object belongs to a different tenant.
        #[error("upload belongs to a different tenant")]
        #[wyrd_error(
            code = "WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT",
            status = 403,
            title = "Upload belongs to a different tenant",
            remediation = "Authenticate with a token whose data_tenant_id matches the upload's tenant prefix."
        )]
        TenantPathForeign,
        /// Object was not present in the configured backend.
        #[error("object not found at {storage_path}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_404_OBJECT_NOT_FOUND",
            status = 404,
            title = "Object not found in backend",
            remediation = "Verify card_uid and relative_path; re-upload if the object was deleted."
        )]
        ObjectNotFound {
            /// Tenant-scoped storage path.
            storage_path: String,
        },
        /// Upload id was not found.
        #[error("upload not found")]
        #[wyrd_error(
            code = "WYRD_STORAGE_404_UPLOAD_NOT_FOUND",
            status = 404,
            title = "Upload id not found",
            remediation = "Use the upload_id returned by POST /v1/tenants/{tenantKey}/cards/upload/init."
        )]
        UploadNotFound,
        /// Upload was already terminal.
        #[error("upload is not pending")]
        #[wyrd_error(
            code = "WYRD_STORAGE_409_UPLOAD_NOT_PENDING",
            status = 409,
            title = "Cannot complete or abort a terminal upload",
            remediation = "Inspect upload status; only pending uploads can be completed or aborted."
        )]
        UploadNotPending,
        /// A standalone File deletion named a Card-owned upload.
        #[error("upload belongs to a Card")]
        #[wyrd_error(
            code = "WYRD_STORAGE_409_UPLOAD_CARD_OWNED",
            status = 409,
            title = "Card files are deleted with their Card",
            remediation = "Delete the owning Card through its Card deletion operation; only standalone Files are deleted by upload id."
        )]
        UploadCardOwned,
        /// Backend encryption verification failed.
        #[error("encryption required but backend HEAD did not advertise SSE")]
        #[wyrd_error(
            code = "WYRD_STORAGE_409_ENCRYPTION_MISSING",
            status = 409,
            title = "Server-side encryption verification failed",
            remediation = "Configure backend server-side encryption and retry."
        )]
        EncryptionMissing,
        /// Object changed during a conditional read.
        #[error("object precondition failed during read")]
        #[wyrd_error(
            code = "WYRD_STORAGE_412_PRECONDITION",
            status = 412,
            title = "Object changed during download",
            remediation = "Delete the partial file and re-issue download init for a fresh URL."
        )]
        PreconditionFailed,
        /// Requested byte range cannot be satisfied.
        #[error("range not satisfiable")]
        #[wyrd_error(
            code = "WYRD_STORAGE_416_RANGE_NOT_SATISFIABLE",
            status = 416,
            title = "Source changed mid-download",
            remediation = "Delete the partial file and sidecar, then re-download."
        )]
        RangeNotSatisfiable,
        /// Backend SDK or IO operation failed.
        #[error("backend storage operation failed: {detail}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_500_BACKEND",
            status = 500,
            title = "Backend storage operation failed",
            remediation = "Retry the operation. If failures persist, check backend dashboard and storage server logs."
        )]
        Backend {
            /// Safe backend detail.
            detail: String,
        },
        /// Storage settings were invalid.
        #[error("storage settings invalid at boot: {detail}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_500_CONFIG_INVALID",
            status = 500,
            title = "Storage settings invalid",
            remediation = "Inspect server startup logs; fix the named env var and restart."
        )]
        ConfigInvalid {
            /// Safe configuration detail.
            detail: String,
        },
        /// Backend credential chain returned no credentials.
        #[error("backend {backend} credential chain returned no credentials")]
        #[wyrd_error(
            code = "WYRD_STORAGE_500_CREDENTIAL_CHAIN",
            status = 500,
            title = "Backend credential chain failed",
            remediation = "Verify backend credentials are reachable in the server environment."
        )]
        CredentialChain {
            /// Backend name.
            backend: String,
        },
        /// Required S3 lifecycle rule was missing.
        #[error("S3 bucket lifecycle missing AbortIncompleteMultipartUpload rule")]
        #[wyrd_error(
            code = "WYRD_STORAGE_500_LIFECYCLE_MISSING",
            status = 500,
            title = "S3 lifecycle missing required rule",
            remediation = "Apply the recommended lifecycle policy for incomplete multipart uploads."
        )]
        LifecycleMissing,
        /// Presigned URL has expired.
        #[error("presigned URL refused as expired: {detail}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_503_PRESIGN_EXPIRED",
            status = 503,
            title = "Presigned URL expired",
            remediation = "Call upload part-url or download init to obtain a fresh URL and retry."
        )]
        PresignExpired {
            /// Safe expiry detail.
            detail: String,
        },
        /// Backend is transiently unavailable.
        #[error("backend transiently unavailable: status {status}")]
        #[wyrd_error(
            code = "WYRD_STORAGE_503_BACKEND_UNAVAILABLE",
            status = 503,
            title = "Backend transiently unavailable",
            remediation = "Retry with exponential backoff."
        )]
        BackendUnavailable {
            /// Backend or synthetic status.
            status: u16,
        },
    }
}

pub use storage::WyrdStorageError;

/// Top-level Wyrd error value passed across crate and wire boundaries.
#[derive(Debug, Clone, Error, Serialize, Deserialize, schemars::JsonSchema, WyrdErrorMeta)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WyrdError {
    /// Request payload failed validation.
    #[error("[WYRD_SPEC_400_VALIDATION] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_VALIDATION",
        status = 400,
        title = "Validation failed",
        remediation = "Check the submitted Wyrd request fields against the published schema and retry."
    )]
    Validation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Loader encountered an IO error reading a card file.
    #[error("[WYRD_LOADER_400_IO] {message}")]
    #[wyrd_error(
        code = "WYRD_LOADER_400_IO",
        status = 400,
        title = "Loader IO error",
        remediation = "Check file permissions and that all referenced files exist."
    )]
    LoaderIo {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Loader encountered a YAML syntax error.
    #[error("[WYRD_LOADER_400_YAML_SYNTAX] {message}")]
    #[wyrd_error(
        code = "WYRD_LOADER_400_YAML_SYNTAX",
        status = 400,
        title = "YAML syntax error",
        remediation = "Fix the YAML syntax error and retry."
    )]
    LoaderYamlSyntax {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Card envelope is missing required fields.
    #[error("[WYRD_LOADER_400_INVALID_ENVELOPE] {message}")]
    #[wyrd_error(
        code = "WYRD_LOADER_400_INVALID_ENVELOPE",
        status = 400,
        title = "Invalid card envelope",
        remediation = "Ensure the card has apiVersion, kind, metadata, and spec fields."
    )]
    LoaderInvalidEnvelope {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Path reference escapes the workspace sandbox.
    #[error("[WYRD_LOADER_400_PATH_ESCAPE] {message}")]
    #[wyrd_error(
        code = "WYRD_LOADER_400_PATH_ESCAPE",
        status = 400,
        title = "Path reference escapes workspace",
        remediation = "Use relative paths within the workspace root."
    )]
    LoaderPathEscape {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Absolute path reference breaks portability (advisory warning).
    #[error("[WYRD_LOADER_400_PATH_ABSOLUTE_ADVISORY] {message}")]
    #[wyrd_error(
        code = "WYRD_LOADER_400_PATH_ABSOLUTE_ADVISORY",
        status = 400,
        title = "Absolute path reference breaks portability",
        remediation = "Use relative paths for portability across environments."
    )]
    LoaderPathAbsoluteAdvisory {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Config load failed.
    #[error("[WYRD_LOADER_400_CONFIG_LOAD_FAILED] {message}")]
    #[wyrd_error(
        code = "WYRD_LOADER_400_CONFIG_LOAD_FAILED",
        status = 400,
        title = "Config load failed",
        remediation = "Check wyrd.toml syntax and structure."
    )]
    LoaderConfigLoadFailed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Requested entity was not found.
    #[error("[WYRD_SPEC_404_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_404_NOT_FOUND",
        status = 404,
        title = "Resource not found",
        remediation = "Check that the referenced Wyrd resource exists."
    )]
    NotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Write was rejected due to a duplicate key or concurrent change.
    #[error("[WYRD_SPEC_409_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_409_CONFLICT",
        status = 409,
        title = "Conflict",
        remediation = "Refresh the resource and retry with the current version or idempotency key."
    )]
    Conflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Unexpected internal failure.
    #[error("[WYRD_SPEC_500_INTERNAL] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_500_INTERNAL",
        status = 500,
        title = "Internal error",
        remediation = "Retry later or inspect server logs using the request ID."
    )]
    Internal {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Upstream dependency failed.
    #[error("[WYRD_SPEC_502_UPSTREAM_FAILURE] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_502_UPSTREAM_FAILURE",
        status = 502,
        title = "Upstream dependency failed",
        remediation = "Check the upstream dependency health and retry policy."
    )]
    UpstreamFailure {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Operation exceeded its deadline.
    #[error("[WYRD_SPEC_504_TIMEOUT] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_504_TIMEOUT",
        status = 504,
        title = "Timeout",
        remediation = "Retry with a longer timeout or reduce the request scope."
    )]
    Timeout {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Caller presented no credential or an unparseable one.
    #[error("[WYRD_AUTH_401_UNAUTHENTICATED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_UNAUTHENTICATED",
        status = 401,
        title = "Not authenticated",
        remediation = "Present a valid Wyrd token as `X-Wyrd-Access-Token: Bearer <token>`."
    )]
    Unauthenticated {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Token signature and shape were valid but the token is past its expiry.
    #[error("[WYRD_AUTH_401_TOKEN_EXPIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_TOKEN_EXPIRED",
        status = 401,
        title = "Token expired",
        remediation = "Re-authenticate to obtain a fresh token."
    )]
    TokenExpired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Token was malformed, had a bad signature, or failed a claim check.
    #[error("[WYRD_AUTH_401_INVALID_TOKEN] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_INVALID_TOKEN",
        status = 401,
        title = "Invalid token",
        remediation = "Re-authenticate to obtain a valid token signed by the current issuer key."
    )]
    InvalidToken {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// `X-Wyrd-Access-Token` header shape is malformed.
    #[error("[WYRD_AUTH_400_BAD_TOKEN_FORMAT] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_BAD_TOKEN_FORMAT",
        status = 400,
        title = "Access token header malformed",
        remediation = "Use `X-Wyrd-Access-Token: Bearer <token>` with a single Bearer credential."
    )]
    BadTokenFormat {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Auth token request used an unsupported grant type.
    #[error("[WYRD_AUTH_400_UNSUPPORTED_GRANT_TYPE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_UNSUPPORTED_GRANT_TYPE",
        status = 400,
        title = "Unsupported grant_type",
        remediation = "Use one of the supported grants listed in `details.supported_grant_types`."
    )]
    UnsupportedGrantType {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A device-code token request (RFC 8628) issued no credential.
    ///
    /// `details.error` carries the RFC 8628 error: `authorization_pending`
    /// and `slow_down` ask the client to keep polling (`slow_down` at an
    /// interval five seconds longer); `access_denied`, `expired_token`, and
    /// `invalid_grant` end the login.
    #[error("[WYRD_AUTH_400_DEVICE_AUTHORIZATION] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_DEVICE_AUTHORIZATION",
        status = 400,
        title = "Device authorization did not issue a credential",
        remediation = "Keep polling on `authorization_pending`, poll five seconds slower on `slow_down`, and start a new login on any other `details.error`."
    )]
    DeviceAuthorization {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload; `error` is the RFC 8628 error name.
        details: serde_json::Value,
    },
    /// OIDC callback state is missing, invalid, or replayed.
    #[error("[WYRD_AUTH_400_INVALID_STATE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_INVALID_STATE",
        status = 400,
        title = "Invalid OIDC state",
        remediation = "Restart the login flow. The callback state is single-use and must match the server-stored login state."
    )]
    InvalidState {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A browser-session-authenticated mutation, login, recovery or logout
    /// carried no `Origin` header, or one that is not the deployment's
    /// public origin.
    #[error("[WYRD_AUTH_403_ORIGIN_REFUSED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_ORIGIN_REFUSED",
        status = 403,
        title = "Request origin refused",
        remediation = "Send browser-session requests from the Wyrd application's own origin; cross-site and origin-less browser-session mutations are refused."
    )]
    OriginRefused {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The sign-in, enrollment, recovery or signup method requested is not
    /// offered now: the operator disabled it, the tenant requires company
    /// SSO, or a prerequisite such as signup or its mail relay is absent.
    #[error("[WYRD_AUTH_403_METHOD_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_METHOD_UNAVAILABLE",
        status = 403,
        title = "Method not available",
        remediation = "Reload the page or read `GET /auth/browser/methods` and use a method it currently offers; retrying the same method does not help until an operator enables it."
    )]
    MethodUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A local username and password did not sign in: an unknown username, a
    /// wrong password, a suspended User, or an account without a local
    /// password, indistinguishably.
    #[error("[WYRD_AUTH_401_PASSWORD_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_PASSWORD_INVALID",
        status = 401,
        title = "Username or password not accepted",
        remediation = "Check the tenant, username and password and try again; a forgotten password is reset with a code from a tenant administrator."
    )]
    PasswordInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Too many failed password verifications in the current fixed window,
    /// for this account or this source.
    #[error("[WYRD_AUTH_429_PASSWORD_ATTEMPTS] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_429_PASSWORD_ATTEMPTS",
        status = 429,
        title = "Too many password attempts",
        remediation = "Wait `details.retry_after_seconds` until the fixed attempt window ends, then try again."
    )]
    PasswordAttempts {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Too many workspace creations in the current fixed window, from this
    /// source or for this provider identity.
    #[error("[WYRD_AUTH_429_SIGNUP_ATTEMPTS] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_429_SIGNUP_ATTEMPTS",
        status = 429,
        title = "Too many workspace signups",
        remediation = "Wait `details.retry_after_seconds` until the fixed signup window ends, then try again."
    )]
    SignupAttempts {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Too many unauthenticated sign-in starts from this source in the
    /// current fixed window; the start recorded nothing.
    #[error("[WYRD_AUTH_429_SIGN_IN_ATTEMPTS] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_429_SIGN_IN_ATTEMPTS",
        status = 429,
        title = "Too many sign-in starts",
        remediation = "Wait `details.retry_after_seconds` until the fixed sign-in window ends, then start the sign-in again."
    )]
    SignInAttempts {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Too many emailed-proof requests (workspace discovery, contact
    /// verification, password reset) from this source or for this account in
    /// the current fixed window; nothing was mailed.
    #[error("[WYRD_AUTH_429_EMAIL_ATTEMPTS] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_429_EMAIL_ATTEMPTS",
        status = 429,
        title = "Too many email requests",
        remediation = "Wait `details.retry_after_seconds` until the fixed email window ends, then ask again."
    )]
    EmailAttempts {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The proven identity already owns the deployment's owned-workspace cap
    /// of signup-created workspaces that are not retired. Waiting does not
    /// clear it.
    #[error("[WYRD_AUTH_403_SIGNUP_WORKSPACE_LIMIT] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_SIGNUP_WORKSPACE_LIMIT",
        status = 403,
        title = "Workspace limit reached",
        remediation = "Sign in to a workspace this identity already owns, or ask an operator to retire one; retrying does not help."
    )]
    SignupWorkspaceLimit {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The configured human challenge refused this workspace creation: the
    /// token is missing, invalid, expired, already used, or was solved on
    /// another hostname or for another action.
    #[error("[WYRD_AUTH_403_SIGNUP_CHALLENGE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_SIGNUP_CHALLENGE",
        status = 403,
        title = "Signup challenge not passed",
        remediation = "Complete the human check on the signup page again and resubmit; each token is used once."
    )]
    SignupChallenge {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An enrollment invitation or password-reset code is malformed, unknown,
    /// expired, revoked, already used, or for another tenant,
    /// indistinguishably.
    #[error("[WYRD_AUTH_401_ONE_TIME_CODE_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_ONE_TIME_CODE_INVALID",
        status = 401,
        title = "One-time code not accepted",
        remediation = "Ask a tenant administrator for a new invitation or reset code; each code is single-use and expires."
    )]
    OneTimeCodeInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Creating a personal credential needs a human sign-in from the last
    /// five minutes.
    #[error("[WYRD_AUTH_403_RECENT_LOGIN_REQUIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_RECENT_LOGIN_REQUIRED",
        status = 403,
        title = "Recent sign-in required",
        remediation = "Sign in again with a method the operation accepts, then retry within five minutes; an API key or recovery session cannot prove a recent sign-in."
    )]
    RecentLoginRequired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The workspace is being deleted and accepts no ordinary request.
    #[error("[WYRD_AUTH_403_WORKSPACE_DELETING] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_WORKSPACE_DELETING",
        status = 403,
        title = "Workspace is being deleted",
        remediation = "A workspace administrator can sign in to the console and restore the workspace until its recovery ends; nothing else is accepted."
    )]
    WorkspaceDeleting {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// OIDC ID token nonce did not match the stored login nonce.
    #[error("[WYRD_AUTH_400_INVALID_NONCE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_INVALID_NONCE",
        status = 400,
        title = "Invalid OIDC nonce",
        remediation = "Restart the login flow. The ID token nonce must match the server-stored login nonce."
    )]
    InvalidNonce {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Rotated or revoked refresh token was presented and the token family was revoked.
    #[error("[WYRD_AUTH_401_REFRESH_REUSED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_REFRESH_REUSED",
        status = 401,
        title = "Refresh token reused",
        remediation = "Re-authenticate. The refresh token family has been revoked because a rotated token was reused."
    )]
    RefreshReused {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Refresh token has been revoked or is no longer valid.
    #[error("[WYRD_AUTH_401_REFRESH_REVOKED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_REFRESH_REVOKED",
        status = 401,
        title = "Refresh token revoked",
        remediation = "Re-authenticate to obtain a new refresh token."
    )]
    RefreshRevoked {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Token exchange would produce a delegation chain deeper than supported.
    #[error("[WYRD_AUTH_400_DELEGATION_DEPTH_EXCEEDED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_DELEGATION_DEPTH_EXCEEDED",
        status = 400,
        title = "Delegation chain exceeds maximum depth",
        remediation = "Reduce the delegation chain; the caller's existing `act` chain plus the requested hop must be at most 5 layers."
    )]
    DelegationDepthExceededIssue {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Token exchange refused because no token scope states the exact
    /// authority the subject and actor share.
    #[error("[WYRD_AUTH_403_UNREPRESENTABLE_DELEGATION] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_UNREPRESENTABLE_DELEGATION",
        status = 403,
        title = "Delegated permissions cannot be represented",
        remediation = "The subject's and actor's shared permissions cannot be represented by token scopes, so the exchange issued no token. Exchange with grants whose exact shared authority fits the supported scopes, such as both parties holding the same explicit gateway deployment or model grant."
    )]
    UnrepresentableDelegation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// CardRef kind cannot back a non-human principal.
    #[error("[WYRD_AUTH_400_PRINCIPAL_KIND_CARD_KIND_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_PRINCIPAL_KIND_CARD_KIND_MISMATCH",
        status = 400,
        title = "CardRef cannot be bound to a non-human principal",
        remediation = "Only Service and Agent cards bind to non-human principals. Re-issue the request with a `card_ref` referencing a Service or Agent card."
    )]
    PrincipalKindCardKindMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Non-human principal CardRef version was not exact.
    #[error("[WYRD_AUTH_400_INVALID_CARD_REF_VERSION] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_INVALID_CARD_REF_VERSION",
        status = 400,
        title = "Non-human principal CardRef.version must be an exact Pin",
        remediation = "Re-issue the request with `card_ref.version` set to an exact `Pin`, for example `1.2.3`; version requirements are rejected for card-bound principals."
    )]
    InvalidCardRefVersion {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Credential (API key or refresh token) has been revoked.
    #[error("[WYRD_AUTH_401_CREDENTIAL_REVOKED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_CREDENTIAL_REVOKED",
        status = 401,
        title = "Credential revoked",
        remediation = "The credential was explicitly revoked. Re-authenticate or request a new credential."
    )]
    CredentialRevoked {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// API key credential could not be accepted.
    #[error("[WYRD_AUTH_401_API_KEY_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_API_KEY_INVALID",
        status = 401,
        title = "API key not found, revoked, or hash mismatch",
        remediation = "Issue a new credential with `wyrd principal credential issue --principal <id>` and update the deployment secret."
    )]
    ApiKeyInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Card-bound token claim is absent or malformed.
    #[error("[WYRD_AUTH_401_INVALID_CARD_REF] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_INVALID_CARD_REF",
        status = 401,
        title = "Non-User token card_ref claim absent or malformed",
        remediation = "Re-issue the token via `POST /auth/token`; ensure the bound non-human principal has a valid structured card_ref."
    )]
    InvalidCardRef {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Card-bound principal graph produced a scope too large for one token.
    #[error("[WYRD_AUTH_413_CARD_SCOPE_TOO_LARGE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_413_CARD_SCOPE_TOO_LARGE",
        status = 413,
        title = "Card scope too large",
        remediation = "Reduce or split the selected root's declared Card graph so its transitive observation-target scope fits the token size limit, or select a root with a smaller graph."
    )]
    CardScopeTooLarge {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An explicitly selected workload root cannot be used by this account.
    #[error("[WYRD_AUTH_401_WORKLOAD_UID_REFUSED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_WORKLOAD_UID_REFUSED",
        status = 401,
        title = "Workload root refused",
        remediation = "`workload_uid` is optional. When supplied it must name an active, registered Service Card version in this tenant that the account's workload restriction allows; unknown and foreign roots are refused identically. Omit it to authenticate the account without workload context, or register the release and pass its exact Card UID."
    )]
    WorkloadUidRefused {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A family-restricted account attempted Card-attributed work without a
    /// validated root.
    #[error("[WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED",
        status = 403,
        title = "Workload context required",
        remediation = "This account is restricted to one workload family, so Card-attributed emission needs the exact release root. Exchange the key with `workload_uid`, send `x-wyrd-workload-uid`, or use the WyrdState loaded for that release. Generic authorized calls do not need a root."
    )]
    WorkloadContextRequired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload; `reason` is `workload_context_required`.
        details: serde_json::Value,
    },
    /// A request header tried to change the root a signed token already pins.
    #[error("[WYRD_AUTH_400_SIGNED_WORKLOAD_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_SIGNED_WORKLOAD_MISMATCH",
        status = 400,
        title = "Workload context differs from the signed root",
        remediation = "The bearer token already pins a workload root, which a request header cannot change. Send the same `x-wyrd-workload-uid` or none, or obtain a separate token for the other release."
    )]
    SignedWorkloadMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload; `reason` is `signed_workload_mismatch`.
        details: serde_json::Value,
    },
    /// Another Service account already owns this workload family.
    #[error("[WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT",
        status = 409,
        title = "Workload family already has a runtime account",
        remediation = "Each Service family has at most one family-restricted runtime account. Issue another credential on that account for rotation or concurrent releases, or first set the existing account's restriction to `unrestricted`."
    )]
    WorkloadBindingConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Presented token carries a delegation chain deeper than supported.
    #[error("[WYRD_AUTH_401_DELEGATION_DEPTH_EXCEEDED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_401_DELEGATION_DEPTH_EXCEEDED",
        status = 401,
        title = "Delegation chain in token exceeds maximum depth",
        remediation = "The presented JWT's `act` chain exceeds the verifier's maximum delegation depth. Re-issue from a shorter chain."
    )]
    DelegationDepthExceededVerify {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A token-exchange party's principal no longer exists in the tenant.
    #[error("[WYRD_AUTH_404_PRINCIPAL_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_404_PRINCIPAL_NOT_FOUND",
        status = 404,
        title = "Requested principal not found in tenant",
        remediation = "The principal named by the `subject_token` or `actor_token` no longer exists in the current tenant. Re-authenticate both parties and retry the exchange."
    )]
    PrincipalNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Tenant-admin create conflicted with an existing row or a live reference.
    #[error("[WYRD_AUTH_409_ADMIN_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_409_ADMIN_CONFLICT",
        status = 409,
        title = "Admin resource already exists or is still referenced",
        remediation = "A trusted issuer or workload binding with this key already exists, or the issuer still has live bindings. Use a distinct key, or delete the bindings first (or with --cascade)."
    )]
    AdminConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A new tenant member would exceed the tenant's member limit.
    #[error("[WYRD_AUTH_409_MEMBER_LIMIT_REACHED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_409_MEMBER_LIMIT_REACHED",
        status = 409,
        title = "Tenant member limit reached",
        remediation = "Delete a member, or raise the tenant's member_limit through the tenant or platform policy route, then retry."
    )]
    MemberLimitReached {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The workspace's hosted subscription is unpaid past its grace period;
    /// `details.stage` is the [`crate::subscription::DelinquencyStage`].
    #[error("[WYRD_AUTH_402_SUBSCRIPTION_UNPAID] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_402_SUBSCRIPTION_UNPAID",
        status = 402,
        title = "Workspace subscription unpaid",
        remediation = "Do not retry. Ask a workspace administrator to read tenant/subscription and resolve the payment: at stage restricted, pay the outstanding invoice; at stage closed, an administrator can still export data and must start a new subscription; at stage review, contact the deployment's operator."
    )]
    SubscriptionUnpaid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload naming the stage.
        details: serde_json::Value,
    },
    /// Tenant-admin get/delete targeted a row absent from the tenant.
    #[error("[WYRD_AUTH_404_ADMIN_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_404_ADMIN_NOT_FOUND",
        status = 404,
        title = "Admin resource not found in tenant",
        remediation = "Confirm the issuer URL (and subject for bindings) and that the resource exists in the current tenant."
    )]
    AdminNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A human-login trust write reached the workload trusted-issuer surface.
    #[error("[WYRD_AUTH_400_HUMAN_CONNECTION_REQUIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_HUMAN_CONNECTION_REQUIRED",
        status = 400,
        title = "Human login uses the tenant OIDC connection",
        remediation = "Trusted issuers and `[[trusted_issuers]]` accept only `principal_kind = workload`. Configure human sign-in through the tenant OIDC connection API: PUT /v1/tenants/{tenantKey}/identity/oidc/candidate, POST /v1/tenants/{tenantKey}/identity/oidc/candidate/test, then POST /v1/tenants/{tenantKey}/identity/oidc/candidate/activate."
    )]
    HumanConnectionRequired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A tenant OIDC connection mutation lost a revision, state, or recovery check.
    #[error("[WYRD_AUTH_409_CONNECTION_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_409_CONNECTION_CONFLICT",
        status = 409,
        title = "Tenant OIDC connection conflict",
        remediation = "Re-read GET /v1/tenants/{tenantKey}/identity/oidc/connections and retry with the current `expected_revision`. Activation also requires a valid recovery API key for a headless principal of this tenant that holds `identity_connections:write`."
    )]
    ConnectionConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Activation named a candidate without a current successful test.
    #[error("[WYRD_AUTH_409_CONNECTION_NOT_TESTED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_409_CONNECTION_NOT_TESTED",
        status = 409,
        title = "Tenant OIDC candidate is not freshly tested",
        remediation = "Run POST /v1/tenants/{tenantKey}/identity/oidc/candidate/test against this exact candidate revision, complete the provider sign-in at the returned authorization_url, and activate within 15 minutes of that successful test."
    )]
    ConnectionNotTested {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A tenant OIDC connection named a client-authentication method Wyrd does not implement.
    #[error("[WYRD_AUTH_400_UNSUPPORTED_CLIENT_AUTH] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_400_UNSUPPORTED_CLIENT_AUTH",
        status = 400,
        title = "Unsupported OIDC client authentication",
        remediation = "Use `SecretBasic` or `SecretPost` with a client secret, or `Public` without one. `private_key_jwt` is not supported for tenant connections."
    )]
    UnsupportedClientAuth {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A gateway administration document violates the gateway contract.
    #[error("[WYRD_GATEWAY_400_INVALID_CONFIGURATION] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_400_INVALID_CONFIGURATION",
        status = 400,
        title = "Invalid gateway configuration",
        remediation = "Correct the field named in `details.field`. Path and body names must match, credential bindings and secret backends must be configured on the server, and deployments must reference an active credential for the same provider."
    )]
    GatewayInvalidConfiguration {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A RUM application, batch, source artifact, or read range is malformed.
    #[error("[WYRD_RUM_400_INVALID_REQUEST] {message}")]
    #[wyrd_error(
        code = "WYRD_RUM_400_INVALID_REQUEST",
        status = 400,
        title = "RUM request is invalid",
        remediation = "Correct the field named in details.field; a batch must declare a release that is an exact version of the application's Service and one of its environments."
    )]
    RumInvalidRequest {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A RUM application, event, or source artifact does not exist in the tenant.
    #[error("[WYRD_RUM_404_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_RUM_404_NOT_FOUND",
        status = 404,
        title = "RUM resource not found in tenant",
        remediation = "List RUM applications or source artifacts to confirm the name exists in the current tenant."
    )]
    RumNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A named gateway credential or deployment does not exist in the tenant.
    #[error("[WYRD_GATEWAY_404_RESOURCE_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_404_RESOURCE_NOT_FOUND",
        status = 404,
        title = "Gateway resource not found in tenant",
        remediation = "List provider credentials or deployments to confirm the name exists in the current tenant."
    )]
    GatewayResourceNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A gateway write conflicts with lifecycle state or a live reference.
    #[error("[WYRD_GATEWAY_409_RESOURCE_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_409_RESOURCE_CONFLICT",
        status = 409,
        title = "Gateway resource conflicts with its current state",
        remediation = "A revoked credential cannot be replaced, a credential referenced by a deployment cannot be deleted, a pricing version's content is immutable, and an identical batch creation still pending cannot be repeated. Use a new name or version, remove the referencing deployment first, or vary the batch metadata."
    )]
    GatewayResourceConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A gateway invocation request violates the invocation contract.
    #[error("[WYRD_GATEWAY_400_INVALID_REQUEST] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_400_INVALID_REQUEST",
        status = 400,
        title = "Invalid gateway request",
        remediation = "Correct the field named in `details.field`. Models use the `<provider>/<model>` projection and a fallback override is a non-empty, duplicate-free list that excludes the requested model."
    )]
    GatewayInvalidRequest {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// No authorized deployment in the tenant serves the requested operation.
    #[error("[WYRD_GATEWAY_404_MODEL_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_404_MODEL_UNAVAILABLE",
        status = 404,
        title = "Gateway model unavailable",
        remediation = "Request a model the tenant has deployed for this operation, or ask a tenant administrator to add a deployment or fallback candidate."
    )]
    GatewayModelUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The call's cost cannot be bounded where policy requires a bound.
    #[error("[WYRD_GATEWAY_422_COST_UNBOUNDED] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_422_COST_UNBOUNDED",
        status = 422,
        title = "Gateway call cost cannot be bounded",
        remediation = "A rejecting budget covers the call or unknown cost is rejected, so the call needs active pricing for its model and a bounded request such as a maximum output token count."
    )]
    GatewayCostUnbounded {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A request, token, or concurrency limit refused the call.
    #[error("[WYRD_GATEWAY_429_LIMIT_EXCEEDED] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_429_LIMIT_EXCEEDED",
        status = 429,
        title = "Gateway limit exceeded",
        remediation = "Retry after `details.retry_after_seconds`, reduce concurrency, or ask a tenant administrator to raise the limit."
    )]
    GatewayLimitExceeded {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A spending budget cannot cover the call's reservation.
    #[error("[WYRD_GATEWAY_429_BUDGET_EXCEEDED] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_429_BUDGET_EXCEEDED",
        status = 429,
        title = "Gateway budget exceeded",
        remediation = "Wait for the next budget period, request a smaller bounded call, or ask a tenant administrator to raise the budget."
    )]
    GatewayBudgetExceeded {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An exhausted tenant resource budget with an explicit `reject` refused
    /// new covered work; `details.violations` lists every blocking budget as a
    /// [`crate::tenant_policy::ResourceBudgetViolation`].
    #[error("[WYRD_USAGE_429_BUDGET_EXCEEDED] {message}")]
    #[wyrd_error(
        code = "WYRD_USAGE_429_BUDGET_EXCEEDED",
        status = 429,
        title = "Tenant resource budget exceeded",
        remediation = "Wait for the ingress budget's next period, delete stored objects through their owners and wait for storage to be measured again, or ask an administrator to raise the budget named in details.violations."
    )]
    ResourceBudgetExceeded {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Every eligible upstream attempt failed.
    #[error("[WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE",
        status = 502,
        title = "Gateway upstream unavailable",
        remediation = "Retry with backoff. If failures persist, a tenant administrator should check the deployment's provider, credential, and fallback configuration."
    )]
    GatewayUpstreamUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The caller deadline elapsed before an attempt completed.
    #[error("[WYRD_GATEWAY_504_DEADLINE_EXCEEDED] {message}")]
    #[wyrd_error(
        code = "WYRD_GATEWAY_504_DEADLINE_EXCEEDED",
        status = 504,
        title = "Gateway deadline exceeded",
        remediation = "Retry with a longer deadline or a smaller request."
    )]
    GatewayDeadlineExceeded {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Auth verification backend is transiently unavailable.
    #[error("[WYRD_AUTH_503_VERIFY_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_503_VERIFY_UNAVAILABLE",
        status = 503,
        title = "Auth verify backend unavailable",
        remediation = "Retry with backoff. Do not re-authenticate; this is an infrastructure failure, not a credential failure."
    )]
    AuthVerifyUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The server holds no usable current authorization state for the
    /// tenant: none was loaded, a newer committed change is known but not yet
    /// applied, or database confirmation has failed for longer than the
    /// freshness bound. Never a missing-permission decision.
    #[error("[WYRD_AUTH_503_AUTHORIZATION_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_503_AUTHORIZATION_UNAVAILABLE",
        status = 503,
        title = "Authorization state unavailable",
        remediation = "Retry with backoff. The credential is still valid; the server cannot confirm current grants until its database is reachable."
    )]
    AuthorizationUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A platform telemetry source cannot answer now: the metrics backend
    /// failed, timed out, or answered outside its bounds, the diagnostic trace
    /// store is unavailable, or this replica's bounded concurrent reads are
    /// all in use. `details.source` names `metrics` or `traces`. Never carries
    /// the backend's address, credentials, or raw error.
    #[error("[WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE",
        status = 503,
        title = "Platform telemetry unavailable",
        remediation = "Retry with backoff. Check the named source's health on the telemetry status route; the other source keeps answering independently."
    )]
    PlatformTelemetryUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// OIDC discovery document is unreachable or does not match the configured issuer.
    #[error("[WYRD_AUTH_503_DISCOVERY_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_503_DISCOVERY_UNAVAILABLE",
        status = 503,
        title = "OIDC discovery unavailable",
        remediation = "Retry with backoff. Do not re-authenticate; this is an infrastructure or issuer-discovery failure."
    )]
    DiscoveryUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Required request field is missing.
    #[error("[WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD] {message}")]
    #[wyrd_error(
        code = "WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD",
        status = 400,
        title = "Required request field is missing",
        remediation = "Include the named field in the request; see the route's OpenAPI schema for the full required set."
    )]
    MissingRequiredField {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Authentication is required before a permission check can run.
    #[error("[WYRD_PERMISSION_401_UNAUTHENTICATED] {message}")]
    #[wyrd_error(
        code = "WYRD_PERMISSION_401_UNAUTHENTICATED",
        status = 401,
        title = "Authentication required",
        remediation = "Send a valid `X-Wyrd-Access-Token: Bearer <token>` header before invoking permission-protected routes."
    )]
    PermissionUnauthenticated {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Caller is authenticated but lacks the required RBAC permission.
    #[error("[WYRD_PERMISSION_403_DENIED_RBAC] {message}")]
    #[wyrd_error(
        code = "WYRD_PERMISSION_403_DENIED_RBAC",
        status = 403,
        title = "Permission denied (RBAC)",
        remediation = "Request the required role from a workspace admin."
    )]
    PermissionDeniedRbac {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Durable role permissions JSONB no longer decodes.
    #[error("[WYRD_PERMISSION_500_ROLE_CORRUPT] {message}")]
    #[wyrd_error(
        code = "WYRD_PERMISSION_500_ROLE_CORRUPT",
        status = 500,
        title = "Role row's permissions JSONB is corrupt",
        remediation = "Inspect the offending row in `wyrd.auth_roles`; restore or rewrite the permissions JSONB with a valid permission array. This is not retryable."
    )]
    RoleCorrupt {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Builtin role names are immutable.
    #[error("[WYRD_RBAC_409_BUILTIN_ROLE_IMMUTABLE_NAME] {message}")]
    #[wyrd_error(
        code = "WYRD_RBAC_409_BUILTIN_ROLE_IMMUTABLE_NAME",
        status = 409,
        title = "Builtin role names are immutable",
        remediation = "Builtin role names are durable identifiers used by JWT role resolution and re-seeding. Create a replacement role instead of renaming a builtin role."
    )]
    BuiltinRoleImmutableName {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Metadata query string failed to parse.
    #[error("[WYRD_QUERY_400_INVALID_SYNTAX] {message}")]
    #[wyrd_error(
        code = "WYRD_QUERY_400_INVALID_SYNTAX",
        status = 400,
        title = "Invalid query syntax",
        remediation = "Fix the query string at the reported offset and retry. See the metadata query grammar."
    )]
    QueryInvalidSyntax {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Query referenced a field or applied an operator the target surface rejects.
    #[error("[WYRD_QUERY_400_INVALID_FIELD] {message}")]
    #[wyrd_error(
        code = "WYRD_QUERY_400_INVALID_FIELD",
        status = 400,
        title = "Invalid query field or operator",
        remediation = "Reference a supported field and use an operator valid for its type. Ordering operators require a numeric or timestamp field."
    )]
    QueryInvalidField {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Query exceeded the predicate-count or nesting-depth cap.
    #[error("[WYRD_QUERY_400_TOO_COMPLEX] {message}")]
    #[wyrd_error(
        code = "WYRD_QUERY_400_TOO_COMPLEX",
        status = 400,
        title = "Query too complex",
        remediation = "Reduce the number of predicates or the nesting depth and retry."
    )]
    QueryTooComplex {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Card spec failed type-driven deserialization.
    #[error("[WYRD_REGISTRY_400_INVALID_CARD_SPEC] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
        status = 400,
        title = "Card spec failed type-driven deserialization",
        remediation = "Verify the kind/spec field combination matches the documented Wyrd v1 schema for that kind."
    )]
    RegistryInvalidCardSpec {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A local WyrdState bundle contains metadata without required payloads.
    #[error("[WYRD_SDK_400_UNHYDRATED_ARTIFACT] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_400_UNHYDRATED_ARTIFACT",
        status = 400,
        title = "Card bundle is missing artifact payloads",
        remediation = "Run wyrd pull for the intended root Card with --output-dir <dir> and without --metadata-only, then load that directory."
    )]
    SdkUnhydratedArtifact {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Python-side runtime Card hydration failed while constructing a usable
    /// local SDK state from a complete bundle.
    ///
    /// The boundary uses this variant when a custom interface, prompt,
    /// artifact loader, or Python object allocation cannot produce the typed
    /// runtime holder required by the SDK. Call sites may expose only safe
    /// structured details in `details`: the authored alias, Card reference,
    /// one of the documented hydration stages, and a concise sanitized
    /// reason. Python traceback locals and object representations are excluded
    /// because they can contain secrets, user data, unstable implementation
    /// details, or non-serializable Python objects.
    #[error("[WYRD_SDK_400_RUNTIME_HYDRATION_FAILED] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_400_RUNTIME_HYDRATION_FAILED",
        status = 400,
        title = "Runtime Card hydration failed",
        remediation = "Provide the required custom interface/load arguments or regenerate a complete compatible bundle."
    )]
    SdkRuntimeHydrationFailed {
        /// Concise human-readable explanation of the runtime hydration
        /// failure, suitable for Python and other public boundaries without
        /// embedding traceback text or object representations.
        message: String,
        /// Safe machine-readable hydration context. Callers may include only
        /// `alias`, `card_ref`, `stage` (`interface`, `prompt`,
        /// `artifact_load`, or `python_allocation`), and a sanitized `reason`;
        /// traceback locals and Python object representations must not be
        /// stored here.
        details: serde_json::Value,
    },
    /// A local WyrdState bundle is malformed or internally inconsistent.
    #[error("[WYRD_SDK_400_INVALID_STATE_BUNDLE] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_400_INVALID_STATE_BUNDLE",
        status = 400,
        title = "Invalid WyrdState bundle",
        remediation = "Pull the intended root Card again with wyrd pull --output-dir <dir>, then load that complete directory."
    )]
    SdkInvalidStateBundle {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A local WyrdState alias does not identify a Card.
    #[error("[WYRD_SDK_404_UNKNOWN_ALIAS] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_404_UNKNOWN_ALIAS",
        status = 404,
        title = "Unknown WyrdState alias",
        remediation = "Use an alias returned by the loaded WyrdState bundle."
    )]
    SdkUnknownAlias {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// `observe.verify` named a Verifier that is not bound in `verified_by`
    /// to the Run view's subject in the hydrated graph.
    ///
    /// Refused locally before any network call.
    #[error("[WYRD_SDK_404_UNKNOWN_VERIFIER] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_404_UNKNOWN_VERIFIER",
        status = 404,
        title = "Verifier is not bound to this subject",
        remediation = "Name a Verifier bound in `verified_by` to the view's subject Card, or open the view on the Card that binds it."
    )]
    SdkUnknownVerifier {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A typed verification read could not decode a requirement's custom
    /// `data` as the caller's type.
    ///
    /// Raised locally after the result arrived; the stored result is
    /// unchanged, nothing reruns, and the payload is never echoed.
    #[error("[WYRD_SDK_422_VERIFICATION_DATA_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_422_VERIFICATION_DATA_INVALID",
        status = 422,
        title = "Verification data does not match the requested type",
        remediation = "Match the requested type to the check's declared data schema, use a union or decoder for mixed shapes, or read the result without a type."
    )]
    SdkVerificationDataInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload: the `requirement` ID and safe `path`.
        details: serde_json::Value,
    },
    /// A verification execution did not settle within the caller's wait.
    ///
    /// The execution may still be queued or running, or its staged
    /// submission may have been lost before queue acceptance; waiting never
    /// invents a result from a status.
    #[error("[WYRD_SDK_504_VERIFICATION_WAIT_TIMEOUT] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_504_VERIFICATION_WAIT_TIMEOUT",
        status = 504,
        title = "Verification execution did not settle in time",
        remediation = "Wait again with the same execution ID, or read its status; a submission lost before queue acceptance never settles and must be submitted again."
    )]
    SdkVerificationWaitTimedOut {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A waited verification execution was cancelled, so it has no result.
    ///
    /// Its stored status keeps the server's `cancelled` code; only a wait
    /// reports the cancellation as this error.
    #[error("[WYRD_SDK_409_VERIFICATION_CANCELLED] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_409_VERIFICATION_CANCELLED",
        status = 409,
        title = "Verification execution was cancelled",
        remediation = "Read the execution's accepted evidence, or submit the verification again; a cancelled execution never resumes."
    )]
    SdkVerificationCancelled {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload: the `execution_id` and its `status`.
        details: serde_json::Value,
    },
    /// A second `start_bifrost` was attempted on a state that already owns a
    /// connected writer.
    ///
    /// One state owns one Bifrost lifetime. Replacing a live writer — even
    /// with identical options — would strand whatever rows the running
    /// producers still hold, so the second start is refused rather than
    /// silently reconnecting.
    #[error("[WYRD_SDK_409_BIFROST_ALREADY_STARTED] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_409_BIFROST_ALREADY_STARTED",
        status = 409,
        title = "WyrdState Bifrost writer is already started",
        remediation = "Reuse the state's existing writer, or shut it down and create a new WyrdState to start again."
    )]
    SdkBifrostAlreadyStarted {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Wyrd's managed telemetry setup found a process-global tracer, meter, or logger
    /// provider Wyrd did not install for this state: the application's own,
    /// or one bound to another state's configured Service.
    ///
    /// Replacing an application's own provider would silently redirect or
    /// drop its telemetry, and reusing another state's would export under the
    /// wrong Service, so Wyrd refuses instead.
    #[error("[WYRD_SDK_409_TELEMETRY_PROVIDER_EXISTS] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_409_TELEMETRY_PROVIDER_EXISTS",
        status = 409,
        title = "An OpenTelemetry provider is already installed",
        remediation = "Turn off Wyrd's managed telemetry setup and add each state's Wyrd span, log, and metric exporters to the application's own providers."
    )]
    SdkTelemetryProviderExists {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// `configure` was called on a state whose Service context is already
    /// fixed.
    ///
    /// The first explicit `configure` or the first Run, client, writer,
    /// telemetry, or adapter use freezes a state's configured Service name,
    /// version, and deployment environment, so every later `configure`
    /// conflicts, including after shutdown.
    #[error("[WYRD_SDK_409_STATE_CONFIG_FROZEN] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_409_STATE_CONFIG_FROZEN",
        status = 409,
        title = "WyrdState configuration is already fixed",
        remediation = "Call configure once, before startup and before opening a Run, or construct another WyrdState for a different configuration."
    )]
    SdkStateConfigFrozen {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A state's managed tracer provider did not finish flushing completed
    /// spans within the OpenTelemetry SDK's configured export bound.
    ///
    /// The state still attempted its native Bifrost drain; `details.native_code`
    /// carries that drain's stable failure code when it also failed.
    #[error("[WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT",
        status = 504,
        title = "Telemetry flush timed out",
        remediation = "Check that the Wyrd server's OTLP endpoint is reachable, raise the OpenTelemetry SDK export timeout if spans are large, and retry flush or shutdown."
    )]
    SdkTelemetryFlushTimeout {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A state's managed tracer provider failed to flush completed spans.
    ///
    /// The state still attempted its native Bifrost drain; `details.native_code`
    /// carries that drain's stable failure code when it also failed.
    #[error("[WYRD_SDK_503_TELEMETRY_FLUSH_FAILED] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_503_TELEMETRY_FLUSH_FAILED",
        status = 503,
        title = "Telemetry flush failed",
        remediation = "Check the OpenTelemetry exporter's logs and the state's credentials, then retry flush or shutdown."
    )]
    SdkTelemetryFlushFailed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An observation was attempted after the state's writer was shut down.
    ///
    /// Graceful shutdown is the durability barrier: once it succeeds the state
    /// stays closed, because accepting a row afterwards would enqueue it onto a
    /// pool that will never drain again.
    #[error("[WYRD_SDK_409_BIFROST_CLOSED] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_409_BIFROST_CLOSED",
        status = 409,
        title = "WyrdState Bifrost writer is closed",
        remediation = "Create a new WyrdState and start its Bifrost writer; a shut-down state stays closed to writes."
    )]
    SdkBifrostClosed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An observation input could not be projected into its fixed table row.
    ///
    /// Raised at the SDK authoring boundary, before queue admission, for an
    /// input shape no canonical observation record accepts: a non-object JSON
    /// root, a nested or array value where a scalar is required, a non-finite
    /// or unrepresentable number, an invalid feature name, or a media
    /// descriptor that names no binding slot.
    #[error("[WYRD_SDK_400_INVALID_OBSERVATION] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_400_INVALID_OBSERVATION",
        status = 400,
        title = "Invalid observation input",
        remediation = "Emit a flat object of boolean, integer, finite float, or string values, with valid feature names and media bindings."
    )]
    SdkInvalidObservation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A typed Card lookup found a Card of a different kind.
    #[error("[WYRD_SDK_400_CARD_KIND_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_SDK_400_CARD_KIND_MISMATCH",
        status = 400,
        title = "WyrdState Card kind mismatch",
        remediation = "Use an alias for a Card of the expected kind."
    )]
    SdkCardKindMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The version block is invalid for this operation.
    #[error("[WYRD_REGISTRY_400_INVALID_VERSION_BLOCK] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_INVALID_VERSION_BLOCK",
        status = 400,
        title = "The version block is invalid for this operation",
        remediation = "Check the error message for the specific constraint: Service and Agent cards require an exact semver pin; version components must fit i64; a scoped bump must stay within the authored range."
    )]
    RegistryInvalidVersionBlock {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Card spec exceeds MAX_SPEC_BYTES (256 KiB).
    #[error("[WYRD_REGISTRY_400_SPEC_TOO_LARGE] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_SPEC_TOO_LARGE",
        status = 400,
        title = "Card spec exceeds MAX_SPEC_BYTES (256 KiB)",
        remediation = "Reduce the spec size or split into multiple cards. If artifacts are inlined, move them to an Artifact card with object_store backing."
    )]
    RegistrySpecTooLarge {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// `metadata.version` was present but empty.
    #[error("[WYRD_REGISTRY_400_VERSION_REQUIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_VERSION_REQUIRED",
        status = 400,
        title = "`metadata.version` is present but empty",
        remediation = "Provide a valid semver string (e.g. `\"1.0.0\"`) or omit `metadata.version` entirely to let the server auto-assign the next version."
    )]
    RegistryVersionRequired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// List `limit` is zero or exceeds the per-tenant cap.
    #[error("[WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE",
        status = 400,
        title = "List `limit` is zero or exceeds the per-tenant cap",
        remediation = "Pass a `limit` in `1..=LIST_LIMIT_MAX` (currently 200)."
    )]
    RegistryListLimitOutOfRange {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// `card_ref.uid` was populated for a registry lookup that resolves by (kind, name, version).
    #[error("[WYRD_REGISTRY_400_CARD_REF_UID_NOT_RESOLVABLE_HERE] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_CARD_REF_UID_NOT_RESOLVABLE_HERE",
        status = 400,
        title = "`card_ref.uid` was populated for a registry lookup that resolves by (kind, name, version)",
        remediation = "Submit the request with `card_ref.uid = None`; the registry resolves by identity tuple. Use `get_card_by_uid` if you have a `card_uid`."
    )]
    RegistryCardRefUidNotResolvableHere {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// `card_ref.version` is a Requirement; this endpoint accepts a Pin.
    #[error("[WYRD_REGISTRY_400_REQUIREMENT_NOT_RESOLVABLE_HERE] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_REQUIREMENT_NOT_RESOLVABLE_HERE",
        status = 400,
        title = "`card_ref.version` is a Requirement; this endpoint accepts a Pin",
        remediation = "Resolve the Requirement to a Pin via the future `resolve_card_ref` endpoint, or pass a Pin directly."
    )]
    RegistryRequirementNotResolvableHere {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// No card matches the supplied identity.
    #[error("[WYRD_REGISTRY_404_CARD_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_404_CARD_NOT_FOUND",
        status = 404,
        title = "No card matches the supplied identity",
        remediation = "Check (kind, name, version) or the `card_uid` is correct and the card is declared in the current tenant."
    )]
    RegistryCardNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A submitted card reference was not found in the caller's tenant.
    #[error("[WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY",
        status = 422,
        title = "Card reference could not be resolved",
        remediation = "Register the referenced card in the current tenant before submitting this card."
    )]
    RegistryUnresolvedDependency {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Defense-in-depth: an existing card with the same identity has a different uid.
    #[error("[WYRD_REGISTRY_500_VERSION_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_500_VERSION_CONFLICT",
        status = 500,
        title = "Card uid mismatch for same identity",
        remediation = "Internal invariant violation; report with the request id and audit_id."
    )]
    RegistryVersionConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Re-declare with the same identity but a different spec_hash; same-version cards are immutable.
    #[error("[WYRD_REGISTRY_409_SPEC_DRIFT] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_409_SPEC_DRIFT",
        status = 409,
        title = "Re-declare with the same identity but a different spec_hash; same-version cards are immutable",
        remediation = "Bump `metadata.version` to publish a new spec, or revert your spec to match the declared version."
    )]
    RegistrySpecDrift {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A Repository declaration could not select its version: the family's
    /// selected version changed after this declaration began.
    #[error("[WYRD_REGISTRY_409_REPOSITORY_SELECTION_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_409_REPOSITORY_SELECTION_CONFLICT",
        status = 409,
        title = "Repository selection changed during declaration",
        remediation = "Another declaration selected details.selected first; its Cards stay registered. Read the Repository Card, then declare again to select your policy over it."
    )]
    RegistryRepositorySelectionConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A Repository's name and provider identity disagree with an established Repository family.
    #[error("[WYRD_REGISTRY_409_REPOSITORY_IDENTITY_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_409_REPOSITORY_IDENTITY_CONFLICT",
        status = 409,
        title = "Repository identity conflict",
        remediation = "A provider repository keeps one Repository Card family: omit the [repository.metadata] name override, or set it to details.established_name; a name already used by another repository needs a different override."
    )]
    RegistryRepositoryIdentityConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A Repository declaration names no provider repository.
    #[error("[WYRD_REGISTRY_400_REPOSITORY_IDENTITY_MISSING] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_REPOSITORY_IDENTITY_MISSING",
        status = 400,
        title = "Repository identity missing",
        remediation = "Declare from a checkout whose origin remote is the connected repository, pass --repository <git-remote-url>, or set [repository.spec] repository_id."
    )]
    RegistryRepositoryIdentityMissing {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Transient Postgres or RLS misconfiguration; retry with backoff.
    #[error("[WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE",
        status = 503,
        title = "Transient Postgres or RLS misconfiguration; retry with backoff",
        remediation = "Retry with exponential backoff (60s cap). If persistent, check Postgres connectivity, the tenant row, and the RLS role bindings."
    )]
    RegistryUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The submitted card graph contains a dependency cycle.
    #[error("[WYRD_REGISTRY_400_DEPENDENCY_CYCLE] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_DEPENDENCY_CYCLE",
        status = 400,
        title = "Card dependency cycle",
        remediation = "Remove the cyclic CardRef dependency and submit an acyclic card graph."
    )]
    RegistryDependencyCycle {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An inline body reached the server with an unresolved nested reference.
    #[error("[WYRD_REGISTRY_400_UNRESOLVED_INLINE_REFERENCE] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_UNRESOLVED_INLINE_REFERENCE",
        status = 400,
        title = "Unresolved inline CardRef",
        remediation = "Resolve nested inline file references in the loader before submitting the card."
    )]
    RegistryUnresolvedInlineReference {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A heavy artifact manifest was included with other submissions.
    #[error("[WYRD_REGISTRY_400_HEAVY_ARTIFACT_NOT_SOLE_SUBMISSION] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_HEAVY_ARTIFACT_NOT_SOLE_SUBMISSION",
        status = 400,
        title = "Heavy artifact submission must be standalone",
        remediation = "Register the artifact-bearing card alone, then reference it from a later composite request."
    )]
    RegistryHeavyArtifactNotSoleSubmission {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A loader-only path reference reached the server.
    #[error("[WYRD_REGISTRY_400_UNRESOLVED_PATH_REF] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_UNRESOLVED_PATH_REF",
        status = 400,
        title = "Unresolved path CardRef",
        remediation = "Expand path references in the loader before submitting the card."
    )]
    RegistryUnresolvedPathRef {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Card registration requires an idempotency key.
    #[error("[WYRD_REGISTRY_400_IDEMPOTENCY_KEY_REQUIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_IDEMPOTENCY_KEY_REQUIRED",
        status = 400,
        title = "Idempotency key required",
        remediation = "Provide a stable Idempotency-Key header and retry the declaration."
    )]
    RegistryIdempotencyKeyRequired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The supplied registration idempotency key is malformed.
    #[error("[WYRD_REGISTRY_400_IDEMPOTENCY_KEY_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_IDEMPOTENCY_KEY_INVALID",
        status = 400,
        title = "Invalid idempotency key",
        remediation = "Provide an 8-256 character Idempotency-Key without whitespace."
    )]
    RegistryIdempotencyKeyInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Two submissions have the same graph identity.
    #[error("[WYRD_SPEC_400_DUPLICATE_SUBMISSION] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_DUPLICATE_SUBMISSION",
        status = 400,
        title = "Duplicate card submission",
        remediation = "Submit each (kind, name, version) identity at most once per request."
    )]
    SpecDuplicateSubmission {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The supplied artifact manifest hash did not match the server hash.
    #[error("[WYRD_REGISTRY_400_MANIFEST_HASH_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_MANIFEST_HASH_MISMATCH",
        status = 400,
        title = "Artifact manifest hash mismatch",
        remediation = "Recompute the JCS manifest hash and retry."
    )]
    RegistryManifestHashMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An artifact path failed relative-path validation.
    #[error("[WYRD_REGISTRY_400_INVALID_ARTIFACT_PATH] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_INVALID_ARTIFACT_PATH",
        status = 400,
        title = "Invalid artifact path",
        remediation = "Use a relative forward-slash path without empty or parent-traversal segments."
    )]
    RegistryInvalidArtifactPath {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A local upload was interrupted by the caller.
    #[error("[WYRD_REGISTRY_400_UPLOAD_INTERRUPTED] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_UPLOAD_INTERRUPTED",
        status = 400,
        title = "Upload interrupted",
        remediation = "Retry the upload while the declaration operation remains pending."
    )]
    RegistryUploadInterrupted {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A list cursor does not match the request filters.
    #[error("[WYRD_REGISTRY_400_CURSOR_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_400_CURSOR_MISMATCH",
        status = 400,
        title = "Cursor does not match filters",
        remediation = "Discard the cursor and restart pagination with the current filters."
    )]
    RegistryCursorMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An idempotency key was reused for different content.
    #[error("[WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT",
        status = 409,
        title = "Idempotency key conflict",
        remediation = "Use the original request with this key or choose a new key for different content."
    )]
    RegistryIdempotencyConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A pending declaration operation has expired.
    #[error("[WYRD_REGISTRY_410_OPERATION_EXPIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_410_OPERATION_EXPIRED",
        status = 410,
        title = "Declaration operation expired",
        remediation = "Start a new declaration with a new idempotency key."
    )]
    RegistryOperationExpired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Artifact verification failed at finalization.
    #[error("[WYRD_REGISTRY_507_ARTIFACT_VERIFY_FAILED] {message}")]
    #[wyrd_error(
        code = "WYRD_REGISTRY_507_ARTIFACT_VERIFY_FAILED",
        status = 507,
        title = "Artifact verification failed",
        remediation = "Re-upload the artifact and retry finalization."
    )]
    RegistryArtifactVerifyFailed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// One subject occurrence binds the same Verifier more than once.
    #[error("[WYRD_SPEC_400_DUPLICATE_VERIFICATION_BINDING] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_DUPLICATE_VERIFICATION_BINDING",
        status = 400,
        title = "Duplicate verification binding",
        remediation = "Remove the duplicate verified_by entry; one subject occurrence binds each Verifier version once."
    )]
    SpecDuplicateVerificationBinding {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A `verified_by` entry names a Card that is not a Verifier.
    #[error("[WYRD_SPEC_400_INVALID_VERIFIER_REF_KIND] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_INVALID_VERIFIER_REF_KIND",
        status = 400,
        title = "Invalid Verifier reference kind",
        remediation = "Set verified_by[..].verifier to a Verifier CardRef."
    )]
    SpecInvalidVerifierRefKind {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// One binding lists the same reaction more than once.
    #[error("[WYRD_SPEC_400_DUPLICATE_BINDING_OPERATOR] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_DUPLICATE_BINDING_OPERATOR",
        status = 400,
        title = "Duplicate binding reaction",
        remediation = "Remove the repeated destination or HTTP request from this on_failure or on_verdict_change list."
    )]
    SpecDuplicateBindingOperator {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// No verification binding with this identity is visible to the caller's tenant.
    #[error("[WYRD_VERIFICATION_404_BINDING_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_404_BINDING_NOT_FOUND",
        status = 404,
        title = "Verification binding not found",
        remediation = "Read the owner Card's card.status.verification.binding_ids and retry with one of those binding IDs."
    )]
    VerificationBindingNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// No Verifier execution with this identity is visible to the caller's
    /// tenant.
    #[error("[WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
        status = 404,
        title = "Verification execution not found",
        remediation = "Use the execution_id returned by POST /v1/tenants/{tenantKey}/verification/enqueue in the same tenant; a just-accepted execution may take a moment to become visible."
    )]
    VerificationExecutionNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The execution is visible, but it has no publication with this name
    /// for the selected producer step, item, iteration, and attempt.
    #[error("[WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND",
        status = 404,
        title = "Verification publication not found",
        remediation = "List GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications and select a listed name with its exact producer attempt, item_index, and iteration_index."
    )]
    VerificationPublicationNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A manual run's target cannot run the requested input.
    #[error("[WYRD_VERIFICATION_400_INVALID_TARGET] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_400_INVALID_TARGET",
        status = 400,
        title = "Invalid verification run target",
        remediation = "Target an existing binding, or an active Verifier Card UID plus an active subject Card UID in this tenant, whose implementation accepts the requested input."
    )]
    VerificationInvalidTarget {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A manual run's Drift window is empty, inverted, or too long.
    #[error("[WYRD_VERIFICATION_400_INVALID_WINDOW] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_400_INVALID_WINDOW",
        status = 400,
        title = "Invalid Drift window",
        remediation = "Send a UTC half-open drift_window with start before end spanning at most 31 days."
    )]
    VerificationInvalidWindow {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The target Verifier cannot run yet, such as an unfitted PSI/SPC baseline.
    #[error("[WYRD_VERIFICATION_409_VERIFIER_NOT_READY] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_409_VERIFIER_NOT_READY",
        status = 409,
        title = "Verifier not ready",
        remediation = "Poll the Verifier Card's card.status.verification.baseline until it is ready, then retry."
    )]
    VerificationNotReady {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A direct execution request or its supplied input is malformed.
    #[error("[WYRD_VERIFICATION_400_INPUT_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_400_INPUT_INVALID",
        status = 400,
        title = "Invalid verification input",
        remediation = "Send { verifier_card_uid, card_uid, inputs } where inputs maps each declared Verifier slot to a json, file, artifact, or trace value; run_id and execution_route_overrides are optional."
    )]
    VerificationInputInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A direct execution request exceeds a documented input bound.
    #[error("[WYRD_VERIFICATION_413_INPUT_TOO_LARGE] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_413_INPUT_TOO_LARGE",
        status = 413,
        title = "Verification input too large",
        remediation = "Keep the request body and each evidence file within the Deployment's verification limits, or upload large files through verification.evidence and pass them by digest."
    )]
    VerificationInputTooLarge {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The direct execution's Verifier or subject is unknown, inactive, or in another tenant.
    #[error("[WYRD_VERIFICATION_404_TARGET_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_404_TARGET_NOT_FOUND",
        status = 404,
        title = "Verification target not found",
        remediation = "Use an active Verifier Card UID and an active subject Card UID declared in the caller's tenant."
    )]
    VerificationTargetNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A PSI or SPC Verifier has no ready fitted baseline to score supplied samples against.
    #[error("[WYRD_VERIFICATION_409_BASELINE_NOT_READY] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_409_BASELINE_NOT_READY",
        status = 409,
        title = "Verification baseline not ready",
        remediation = "Poll the Verifier Card's card.status.verification.baseline until it is ready, then retry."
    )]
    VerificationBaselineNotReady {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A PSI or SPC Verifier's baseline was fitted under an earlier fitted-profile format.
    #[error("[WYRD_VERIFICATION_409_BASELINE_LEGACY] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_409_BASELINE_LEGACY",
        status = 409,
        title = "Verification baseline legacy",
        remediation = "Register a new Verifier version so its baseline is refitted under the current format."
    )]
    VerificationBaselineLegacy {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A group snapshot still saw a source result without that execution's
    /// input more than five minutes past the group's due time; the group is
    /// consumed with this error instead of judging partial evidence.
    #[error("[WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE",
        status = 409,
        title = "Verification snapshot incomplete",
        remediation = "Check Bifrost publication for the named source executions, then submit a new turn to the group."
    )]
    VerificationSnapshotIncomplete {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload naming the source executions.
        details: Value,
    },
    /// Supplied input lacks a feature the Verifier needs or carries the wrong value type.
    #[error("[WYRD_VERIFICATION_422_INPUT_INCOMPATIBLE] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_422_INPUT_INCOMPATIBLE",
        status = 422,
        title = "Verification input incompatible",
        remediation = "Supply every feature the Verifier scores, with the value type its baseline or profile expects."
    )]
    VerificationInputIncompatible {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The Verifier judges a scheduled window, which direct execution cannot supply.
    #[error("[WYRD_VERIFICATION_422_INPUT_UNSUPPORTED] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_422_INPUT_UNSUPPORTED",
        status = 422,
        title = "Verification input unsupported",
        remediation = "Execute and enqueue run request-scoped Verifiers; a Verifier that judges a scheduled window runs only on its binding schedule."
    )]
    VerificationInputUnsupported {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// No Verifier subscribes to the published deferred input for the
    /// repository; nothing was retained.
    #[error("[WYRD_VERIFICATION_409_EVIDENCE_UNMATCHED] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_409_EVIDENCE_UNMATCHED",
        status = 409,
        title = "Verification evidence unmatched",
        remediation = "Check the input name and repository: publish only an input a Verifier bound to the connected repository declares with deferred: true. Nothing was retained, so publish again once a binding subscribes."
    )]
    VerificationEvidenceUnmatched {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// Different evidence was already accepted for the same repository,
    /// commit, and input.
    #[error("[WYRD_VERIFICATION_409_EVIDENCE_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_409_EVIDENCE_CONFLICT",
        status = 409,
        title = "Verification evidence conflict",
        remediation = "Accepted evidence is never replaced: republish the original content to replay its receipt, or publish the new content for a new commit."
    )]
    VerificationEvidenceConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The execution records no approval occurrence with this id.
    #[error("[WYRD_VERIFICATION_404_APPROVAL_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_404_APPROVAL_NOT_FOUND",
        status = 404,
        title = "Verification approval not found",
        remediation = "Read the execution and decide an approval_id listed in its approvals."
    )]
    VerificationApprovalNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The approval occurrence is no longer pending: another decision was
    /// accepted, or its execution ended, expired, or was superseded.
    #[error("[WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_409_APPROVAL_NOT_PENDING",
        status = 409,
        title = "Verification approval not pending",
        remediation = "An accepted decision is final and an ended execution takes none: read the execution for the occurrence's status, and decide a pending occurrence of a current execution instead."
    )]
    VerificationApprovalNotPending {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload naming the occurrence's status.
        details: Value,
    },
    /// The execution's selected result holds no valid code review report
    /// with this finding: the report is missing, invalid, ambiguous or
    /// unreadable, or names no such finding.
    #[error("[WYRD_VERIFICATION_404_FINDING_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_404_FINDING_NOT_FOUND",
        status = 404,
        title = "Verification finding not found",
        remediation = "Read the execution's details: feedback targets a finding of its one valid retained report, by that report's producer step, fanout item and finding ID."
    )]
    VerificationFindingNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload naming the target.
        details: Value,
    },
    /// The caller's feedback changed since the revision the save names, so
    /// the save would overwrite newer feedback.
    #[error("[WYRD_VERIFICATION_409_FEEDBACK_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_409_FEEDBACK_CONFLICT",
        status = 409,
        title = "Verification feedback conflict",
        remediation = "Read the finding's feedback again and save against its current revision, or keep the newer feedback."
    )]
    VerificationFeedbackConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload naming the current revision.
        details: Value,
    },
    /// An agent check's provider failed after the check's own retry budget.
    #[error("[WYRD_VERIFICATION_502_DEPENDENCY_FAILED] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_502_DEPENDENCY_FAILED",
        status = 502,
        title = "Verification dependency failed",
        remediation = "The agent check's provider failed after its own retries; retry the request deliberately once the provider recovers."
    )]
    VerificationDependencyFailed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// An Agent step or check requested a tool after spending its whole
    /// invocation allowance of direct and Python-originated tool requests.
    #[error("[WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED",
        status = 422,
        title = "Verification tool budget exceeded",
        remediation = "Make fewer tool calls per Agent step or check, for example by reducing evidence inside one code.run program, or raise WYRD_VERIFICATION_AGENT_TOOL_MAX_CALLS on the server."
    )]
    VerificationToolBudgetExceeded {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload naming the limit.
        details: Value,
    },
    /// A direct execution exceeded its 60-second deadline.
    #[error("[WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT",
        status = 504,
        title = "Verification execution timed out",
        remediation = "Reduce the supplied input or the Verifier's judge work so one execution completes within 60 seconds."
    )]
    VerificationExecutionTimedOut {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// This server process has no staging capacity for a verification now.
    ///
    /// Admission is refused before anything is staged, so no source row of
    /// the refused call exists and the identical call may be retried whole.
    #[error("[WYRD_VERIFICATION_429_STAGING_FULL] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_429_STAGING_FULL",
        status = 429,
        title = "Verification staging is full",
        remediation = "Nothing of the refused call was staged: retry the identical call after `details.retry_after_seconds`, or lower the request rate."
    )]
    VerificationStagingFull {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// This server's deployment target does not run the requested Verifier
    /// work.
    ///
    /// Refused before authorization, admission, or any write, so nothing of
    /// the refused call exists and the identical call may be sent to a server
    /// whose target runs it.
    #[error("[WYRD_VERIFICATION_421_WRONG_TARGET] {message}")]
    #[wyrd_error(
        code = "WYRD_VERIFICATION_421_WRONG_TARGET",
        status = 421,
        title = "Verification sent to the wrong target",
        remediation = "Nothing of the refused call was recorded: send synchronous verify to a `direct` or `combined` server and queued work (enqueue, webhooks, deferred evidence, approvals, cancellation) to a `worker` or `combined` server; `details.target` names this server's target."
    )]
    VerificationWrongTarget {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload naming this server's target and the
        /// refused work.
        details: Value,
    },
    /// A reaction or destination template, URL origin, or header is invalid.
    #[error("[WYRD_SPEC_400_INVALID_OPERATOR] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_INVALID_OPERATOR",
        status = 400,
        title = "Invalid reaction",
        remediation = "Reference only failure-context fields in {{field}} templates, keep the URL origin literal https, and do not author server-owned headers."
    )]
    SpecInvalidOperator {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A reaction or destination names a connection that is missing, disabled, of another provider, or of incompatible authority.
    #[error("[WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE",
        status = 400,
        title = "Operator connection unavailable",
        remediation = "Create or re-enable an active connection of this provider with this name in the tenant, whose HTTP origin and auth scheme match the reaction."
    )]
    SpecOperatorConnectionUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A binding names a workspace destination that is missing or disabled.
    #[error("[WYRD_SPEC_400_DESTINATION_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_DESTINATION_UNAVAILABLE",
        status = 400,
        title = "Notification destination unavailable",
        remediation = "Name an enabled notification destination that exists in this workspace, or ask a workspace administrator to create or enable it."
    )]
    SpecDestinationUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// No notification destination with this identity is visible to the
    /// caller's workspace.
    #[error("[WYRD_DESTINATION_404_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_DESTINATION_404_NOT_FOUND",
        status = 404,
        title = "Notification destination not found",
        remediation = "List GET /v1/tenants/{tenantKey}/destinations in the same workspace and retry with one of those destination IDs."
    )]
    DestinationNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The workspace already has a destination of this name, or the
    /// destination changed after the caller read it.
    #[error("[WYRD_DESTINATION_409_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_DESTINATION_409_CONFLICT",
        status = 409,
        title = "Notification destination conflict",
        remediation = "For a create, choose another name or PATCH the existing destination; for an edit or a test, read the destination again and retry with its current revision."
    )]
    DestinationConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A Card version still references the destination, so it cannot be removed.
    #[error("[WYRD_DESTINATION_409_IN_USE] {message}")]
    #[wyrd_error(
        code = "WYRD_DESTINATION_409_IN_USE",
        status = 409,
        title = "Notification destination in use",
        remediation = "Remove the binding reference before deleting, or PATCH the destination to `disabled` to stop its deliveries."
    )]
    DestinationInUse {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The workspace sent its allowed number of notification tests in the
    /// current window; nothing was sent.
    #[error("[WYRD_DESTINATION_429_TEST_ATTEMPTS] {message}")]
    #[wyrd_error(
        code = "WYRD_DESTINATION_429_TEST_ATTEMPTS",
        status = 429,
        title = "Too many notification tests",
        remediation = "Wait `details.retry_after_seconds`, then send the test again."
    )]
    DestinationTestAttempts {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// No Operator connection with this identity is visible to the caller's tenant.
    #[error("[WYRD_OPERATOR_404_CONNECTION_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_OPERATOR_404_CONNECTION_NOT_FOUND",
        status = 404,
        title = "Operator connection not found",
        remediation = "List GET /v1/tenants/{tenantKey}/operator-connections in the same tenant and retry with one of those connection IDs."
    )]
    OperatorConnectionNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The tenant already has an Operator connection of this provider and
    /// name, or an update lost to a concurrent write.
    #[error("[WYRD_OPERATOR_409_CONNECTION_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_OPERATOR_409_CONNECTION_CONFLICT",
        status = 409,
        title = "Operator connection conflict",
        remediation = "For a create, choose another name or PATCH the existing connection to rotate its secret; for a concurrent update, read the connection again and retry."
    )]
    OperatorConnectionConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// An Operator connection write is malformed or targets the wrong provider.
    #[error("[WYRD_OPERATOR_400_INVALID_CONNECTION] {message}")]
    #[wyrd_error(
        code = "WYRD_OPERATOR_400_INVALID_CONNECTION",
        status = 400,
        title = "Invalid Operator connection",
        remediation = "Send the provider-tagged shape matching the connection's provider with a non-empty secret and a normalized https origin."
    )]
    OperatorConnectionInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// Stored-secret encryption could not seal or open an Operator connection
    /// secret.
    #[error("[WYRD_OPERATOR_503_KEY_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_OPERATOR_503_KEY_UNAVAILABLE",
        status = 503,
        title = "Operator connection key unavailable",
        remediation = "Configure [kms] (WYRD_KMS_*) and restore its wrapping backend so it can serve the active and retained keys, then retry."
    )]
    OperatorKeyUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// This deployment has no GitHub App configured, so only the GitHub integration is unavailable.
    #[error("[WYRD_GITHUB_503_NOT_CONFIGURED] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_503_NOT_CONFIGURED",
        status = 503,
        title = "GitHub integration not configured",
        remediation = "Ask the deployment operator to configure the GitHub App (WYRD_GITHUB_* settings) and restart the server; every other Wyrd operation is unaffected."
    )]
    GithubNotConfigured {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// GitHub could not be reached or returned an unusable answer.
    #[error("[WYRD_GITHUB_503_PROVIDER_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_503_PROVIDER_UNAVAILABLE",
        status = 503,
        title = "GitHub unavailable",
        remediation = "Retry after the GitHub API recovers; when it persists, check the configured API URL, App credentials and network policy."
    )]
    GithubUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The tenant has no connected GitHub installation.
    #[error("[WYRD_GITHUB_404_NOT_CONNECTED] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_404_NOT_CONNECTED",
        status = 404,
        title = "GitHub not connected",
        remediation = "Connect the tenant with POST /v1/tenants/{tenantKey}/integrations/github/connect and complete the GitHub installation and authorization in a signed-in browser."
    )]
    GithubNotConnected {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A GitHub setup or callback did not complete a verified connection transaction.
    #[error("[WYRD_GITHUB_403_CONNECTION_REFUSED] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_403_CONNECTION_REFUSED",
        status = 403,
        title = "GitHub connection refused",
        remediation = "Begin a new connection with POST /v1/tenants/{tenantKey}/integrations/github/connect and finish it in a browser signed in to Wyrd as the same principal, authorizing a GitHub account that can access the installation; details.reason names the refused check."
    )]
    GithubConnectionRefused {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The verified association would break one-installation-per-tenant or one-tenant-per-installation, or the connection changed while it was in progress.
    #[error("[WYRD_GITHUB_409_CONNECTION_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_409_CONNECTION_CONFLICT",
        status = 409,
        title = "GitHub connection conflict",
        remediation = "An installation belongs to at most one tenant and a tenant to one installation: disconnect the existing association first, or begin a new connection when details.reason is connection_changed."
    )]
    GithubConnectionConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// No Run matches the identity, or the caller may not read it.
    #[error("[WYRD_EXPERIMENT_404_RUN_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_EXPERIMENT_404_RUN_NOT_FOUND",
        status = 404,
        title = "No Run matches the supplied identity",
        remediation = "Check the Run id and that the caller may read its Experiment in the current tenant."
    )]
    ExperimentRunNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A tracking value, path, query, or source violates the published contract.
    #[error("[WYRD_EXPERIMENT_422_INVALID_INPUT] {message}")]
    #[wyrd_error(
        code = "WYRD_EXPERIMENT_422_INVALID_INPUT",
        status = 422,
        title = "Experiment tracking input is invalid",
        remediation = "Correct the field details.field names as details.reason describes, then send the request again."
    )]
    ExperimentInvalidInput {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A parameter already has a different value in this Run.
    #[error("[WYRD_EXPERIMENT_409_PARAMETER_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT",
        status = 409,
        title = "Parameter already has a different value",
        remediation = "A parameter's first value is fixed for its Run: record changed hyperparameters in another Run."
    )]
    ExperimentParameterConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A write or resume targets a terminal Run, or a child names a parent that is not running.
    #[error("[WYRD_EXPERIMENT_409_RUN_CLOSED] {message}")]
    #[wyrd_error(
        code = "WYRD_EXPERIMENT_409_RUN_CLOSED",
        status = 409,
        title = "Run is closed",
        remediation = "A finished, failed, or killed Run accepts no records, resume, or child Runs: start another Run."
    )]
    ExperimentRunClosed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// An end names a terminal status other than the one recorded.
    #[error("[WYRD_EXPERIMENT_409_STATUS_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_EXPERIMENT_409_STATUS_CONFLICT",
        status = 409,
        title = "Run already ended with another status",
        remediation = "Read the Run to see its recorded terminal status; ending again with that status succeeds."
    )]
    ExperimentStatusConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A request idempotency key was reused with changed content.
    #[error("[WYRD_EXPERIMENT_409_REQUEST_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_EXPERIMENT_409_REQUEST_CONFLICT",
        status = 409,
        title = "Idempotency key was reused with changed content",
        remediation = "Retry the original request unchanged, or send the new content under a new idempotency key."
    )]
    ExperimentRequestConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// The repository is not both selected by the tenant and currently accessible to its installation.
    #[error("[WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE",
        status = 403,
        title = "GitHub repository not accessible",
        remediation = "Select the repository in the tenant's GitHub installation and reconnect, or restore the installation; Wyrd uses a repository only while the installation can reach it and the tenant selected it."
    )]
    GithubRepositoryInaccessible {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A GitHub webhook delivery carried no valid X-Hub-Signature-256.
    #[error("[WYRD_GITHUB_401_WEBHOOK_REFUSED] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_401_WEBHOOK_REFUSED",
        status = 401,
        title = "GitHub webhook refused",
        remediation = "Configure the GitHub App's webhook secret to equal the deployment's WYRD_GITHUB_WEBHOOK_SECRET."
    )]
    GithubWebhookRefused {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A GitHub integration request, setup redirect, callback or webhook payload is malformed.
    #[error("[WYRD_GITHUB_400_INVALID_REQUEST] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_400_INVALID_REQUEST",
        status = 400,
        title = "Invalid GitHub request",
        remediation = "Send the documented query parameters or JSON body; details.field names the rejected part."
    )]
    GithubRequestInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A fresh review was requested for a pull request that cannot be reviewed now.
    #[error("[WYRD_GITHUB_409_PULL_REQUEST_NOT_REVIEWABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_GITHUB_409_PULL_REQUEST_NOT_REVIEWABLE",
        status = 409,
        title = "Pull request not reviewable",
        remediation = "Request a review only for an open, ready pull request of a repository whose selected Repository declares pull_request bindings; details.reason is not_found, closed, draft or no_bindings, and no work was accepted."
    )]
    GithubPullRequestNotReviewable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: Value,
    },
    /// A binding's activation cannot run its Verifier.
    #[error("[WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH",
        status = 400,
        title = "Activation does not match Verifier",
        remediation = "Set a schedule runs_on only for a Verifier whose samples slots declare the recorded features it judges; set group_end only for a Verifier with source inputs, reacting through on_verdict_change; use pull_request only on Repository bindings; supply other evidence through verify or submit."
    )]
    SpecTriggerActivationMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A Service component references a peer-only Card kind.
    #[error("[WYRD_SPEC_400_INVALID_SERVICE_COMPONENT_KIND] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_INVALID_SERVICE_COMPONENT_KIND",
        status = 400,
        title = "Invalid Service component kind",
        remediation = "Move the Verifier out of Service.components and attach it with verified_by."
    )]
    SpecInvalidServiceComponentKind {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A Service-root bundle includes a Verifier no local subject binds.
    #[error("[WYRD_SPEC_400_UNBOUND_VERIFIER_PEER] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_400_UNBOUND_VERIFIER_PEER",
        status = 400,
        title = "Unbound Verifier peer",
        remediation = "Add the Verifier CardRef to the Service, a Service component, or a submitted Agent verified_by list, or declare the shared Verifier separately."
    )]
    SpecUnboundVerifierPeer {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// TypeScript heavy-upload support is deferred to another surface.
    #[error("[WYRD_TS_501_HEAVY_UPLOAD_DEFERRED] {message}")]
    #[wyrd_error(
        code = "WYRD_TS_501_HEAVY_UPLOAD_DEFERRED",
        status = 501,
        title = "TypeScript heavy upload is deferred",
        remediation = "Use the CLI or Python SDK for heavy artifact uploads."
    )]
    TsHeavyUploadDeferred {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The backing Service or Agent card has been soft-deleted.
    #[error("[WYRD_AUTH_403_PRINCIPAL_ORPHANED] {message}")]
    #[wyrd_error(
        code = "WYRD_AUTH_403_PRINCIPAL_ORPHANED",
        status = 403,
        title = "The backing Service or Agent card has been soft-deleted",
        remediation = "Re-declare the card or use a different principal to obtain a token."
    )]
    PrincipalOrphaned {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Storage subsystem error with a stable storage-specific public code.
    #[error(transparent)]
    #[wyrd_error(delegate)]
    Storage {
        /// Stable storage error catalog value.
        #[from]
        #[serde(flatten)]
        error: WyrdStorageError,
    },
    /// Vala/Bifrost OLAP error with a stable `WYRD_VALA_*` public code.
    #[error(transparent)]
    #[wyrd_error(delegate)]
    Vala {
        /// Stable wire Bifrost error catalog value.
        #[from]
        #[serde(flatten)]
        error: crate::vala::error::BifrostError,
    },
    /// DataCard validation failed.
    #[error("[WYRD_DATA_400_VALIDATION] {message}")]
    #[wyrd_error(
        code = "WYRD_DATA_400_VALIDATION",
        status = 400,
        title = "DataCard validation failed",
        remediation = "Fix the DataCard schema, artifact, stats, or interface metadata."
    )]
    DataValidation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Python data input could not be classified as a supported DataCard source.
    #[error("[WYRD_DATA_400_UNKNOWN_DATA_TYPE] {message}")]
    #[wyrd_error(
        code = "WYRD_DATA_400_UNKNOWN_DATA_TYPE",
        status = 400,
        title = "Unknown DataCard data type",
        remediation = "Pass a supported data object, path, or explicit DataInterface."
    )]
    DataUnknownDataType {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A DataCard split declaration is invalid.
    #[error("[WYRD_DATA_400_INVALID_SPLIT_RULE] {message}")]
    #[wyrd_error(
        code = "WYRD_DATA_400_INVALID_SPLIT_RULE",
        status = 400,
        title = "Invalid DataCard split rule",
        remediation = "Use a supported split operator and reference schema columns that exist."
    )]
    DataInvalidSplitRule {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A DataCard target column is absent from the declared schema.
    #[error("[WYRD_DATA_400_TARGET_COLUMN_UNKNOWN] {message}")]
    #[wyrd_error(
        code = "WYRD_DATA_400_TARGET_COLUMN_UNKNOWN",
        status = 400,
        title = "Unknown DataCard target column",
        remediation = "Declare target columns that exist in the DataCard schema."
    )]
    DataTargetColumnUnknown {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A Python DataCard interface option was invalid.
    #[error("[WYRD_DATA_400_INVALID_INTERFACE_OPTION] {message}")]
    #[wyrd_error(
        code = "WYRD_DATA_400_INVALID_INTERFACE_OPTION",
        status = 400,
        title = "Invalid DataCard interface option",
        remediation = "Use one of the supported interface option values."
    )]
    DataInvalidInterfaceOption {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Interface metadata was required but could not be inferred.
    #[error("[WYRD_DATA_400_INTERFACE_METADATA_REQUIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_DATA_400_INTERFACE_METADATA_REQUIRED",
        status = 400,
        title = "DataCard interface metadata required",
        remediation = "Pass an explicit DataInterface with enough metadata to describe the data source."
    )]
    DataInterfaceMetadataRequired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Drift Verifier implementation validation failed.
    #[error("[WYRD_DRIFT_400_VALIDATION] {message}")]
    #[wyrd_error(
        code = "WYRD_DRIFT_400_VALIDATION",
        status = 400,
        title = "Drift Verifier validation failed",
        remediation = "Fix the drift implementation profile, condition, or signal fields."
    )]
    DriftValidation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A drift signal variant is not compatible with the requested method.
    #[error("[WYRD_DRIFT_400_SIGNAL_METHOD_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_DRIFT_400_SIGNAL_METHOD_MISMATCH",
        status = 400,
        title = "Drift signal/method mismatch",
        remediation = "Use a signal variant supported by the chosen DriftMethod (see DriftSpec docs)."
    )]
    DriftSignalMethodMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A drift method that requires a profile was registered without one.
    #[error("[WYRD_DRIFT_400_PROFILE_REQUIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_DRIFT_400_PROFILE_REQUIRED",
        status = 400,
        title = "Drift profile required",
        remediation = "Attach the method-matching DriftProfile (PsiProfile, SpcProfile, or CustomProfile)."
    )]
    DriftProfileRequired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Python model input could not be classified as a supported ModelCard interface.
    #[error("[WYRD_MODEL_400_UNKNOWN_MODEL_TYPE] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_400_UNKNOWN_MODEL_TYPE",
        status = 400,
        title = "Unknown ModelCard model type",
        remediation = "Pass a supported model object or an explicit ModelInterface."
    )]
    ModelUnknownModelType {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Source card validation failed.
    #[error("[WYRD_SOURCE_400_VALIDATION] {message}")]
    #[wyrd_error(
        code = "WYRD_SOURCE_400_VALIDATION",
        status = 400,
        title = "Source card validation failed",
        remediation = "Fix Source card connection coordinates or auth env-var names and retry."
    )]
    SourceValidation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Card code-origin provenance failed validation.
    #[error("[WYRD_ORIGIN_400_VALIDATION] {message}")]
    #[wyrd_error(
        code = "WYRD_ORIGIN_400_VALIDATION",
        status = 400,
        title = "Card origin validation failed",
        remediation = "Provide a non-empty repo and a 7-40 character lowercase hex commit; omit empty path values."
    )]
    OriginValidation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// ModelCard validation failed.
    #[error("[WYRD_MODEL_400_VALIDATION] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_400_VALIDATION",
        status = 400,
        title = "ModelCard validation failed",
        remediation = "Fix the ModelCard signature, framework version, or interface configuration."
    )]
    ModelValidation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A ModelCard signature was missing required fields.
    #[error("[WYRD_MODEL_400_MISSING_SIGNATURE] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_400_MISSING_SIGNATURE",
        status = 400,
        title = "Missing model signature",
        remediation = "Pass signature fields explicitly or build a ModelSignature before declaration."
    )]
    ModelMissingSignature {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A ModelCard signature dtype was not canonical.
    #[error("[WYRD_MODEL_400_DTYPE_NORMALIZE_FAILED] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_400_DTYPE_NORMALIZE_FAILED",
        status = 400,
        title = "Could not normalize signature dtype",
        remediation = "Provide a FieldSpec with a canonical Arrow logical dtype string."
    )]
    ModelDtypeNormalizeFailed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A ModelCard signature shape was invalid.
    #[error("[WYRD_MODEL_400_SHAPE_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_400_SHAPE_INVALID",
        status = 400,
        title = "Invalid model signature shape",
        remediation = "Use Dim::Fixed(n) with n > 0 or Dim::Dynamic(name) for unknown dimensions."
    )]
    ModelShapeInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A Hugging Face revision was invalid.
    #[error("[WYRD_MODEL_400_HF_REVISION_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_400_HF_REVISION_INVALID",
        status = 400,
        title = "Invalid HuggingFace revision",
        remediation = "Pass a 7-40 character lowercase hex revision from the HuggingFace repo."
    )]
    ModelHfRevisionInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A Hugging Face task was missing.
    #[error("[WYRD_MODEL_400_HF_TASK_MISSING] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_400_HF_TASK_MISSING",
        status = 400,
        title = "Missing HuggingFace task",
        remediation = "Set HuggingfaceMeta.hf_task before saving."
    )]
    ModelHfTaskMissing {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A custom loader declaration was invalid.
    #[error("[WYRD_MODEL_400_CUSTOM_LOADER_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_400_CUSTOM_LOADER_INVALID",
        status = 400,
        title = "Invalid custom loader",
        remediation = "Set CustomMeta.loader_module and CustomMeta.loader_class to non-empty values."
    )]
    ModelCustomLoaderInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A ModelCard sample or artifact serializer is unavailable.
    #[error("[WYRD_MODEL_501_SERIALIZER_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_MODEL_501_SERIALIZER_UNAVAILABLE",
        status = 501,
        title = "Required serializer unavailable",
        remediation = "Install the Wyrd Python extra for the required framework serializer."
    )]
    ModelSerializerUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// PromptCard variable name was invalid.
    #[error("[WYRD_PROMPT_400_INVALID_VARIABLE_NAME] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_INVALID_VARIABLE_NAME",
        status = 400,
        title = "Invalid variable name",
        remediation = "Variable names must match ^[a-zA-Z_][a-zA-Z0-9_]*$."
    )]
    PromptInvalidVariableName {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// PromptCard request referenced an undeclared media placeholder.
    #[error("[WYRD_PROMPT_422_UNDECLARED_MEDIA_PLACEHOLDER] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_422_UNDECLARED_MEDIA_PLACEHOLDER",
        status = 422,
        title = "Undeclared media placeholder in request",
        remediation = "Bind only media placeholders the Prompt references as ${media:name}."
    )]
    PromptUndeclaredMediaPlaceholder {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Media placeholder was not isolated in its own text part.
    #[error("[WYRD_PROMPT_422_MEDIA_PLACEHOLDER_NOT_ISOLATED] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_422_MEDIA_PLACEHOLDER_NOT_ISOLATED",
        status = 422,
        title = "Media placeholder is not isolated",
        remediation = "Ensure each ${media:name} token occupies its own native text part before binding."
    )]
    PromptMediaPlaceholderNotIsolated {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Media placeholder appeared in system content.
    #[error("[WYRD_PROMPT_400_MEDIA_IN_SYSTEM_MESSAGE] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_MEDIA_IN_SYSTEM_MESSAGE",
        status = 400,
        title = "Media placeholder in system message",
        remediation = "Move media placeholders to user or assistant content."
    )]
    PromptMediaInSystemMessage {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Provider does not support this media kind/source.
    #[error("[WYRD_PROMPT_400_UNSUPPORTED_MEDIA_FOR_PROVIDER] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_UNSUPPORTED_MEDIA_FOR_PROVIDER",
        status = 400,
        title = "Unsupported media for provider",
        remediation = "Use a media source supported by the selected provider."
    )]
    PromptUnsupportedMediaForProvider {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Media MIME type or URI was invalid.
    #[error("[WYRD_PROMPT_400_INVALID_MEDIA_TYPE] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_INVALID_MEDIA_TYPE",
        status = 400,
        title = "Invalid media type",
        remediation = "Supply the required MIME type and a provider-supported URI."
    )]
    PromptInvalidMediaType {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt render call omitted a declared media variable.
    #[error("[WYRD_PROMPT_422_MISSING_MEDIA_VARIABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_422_MISSING_MEDIA_VARIABLE",
        status = 422,
        title = "Media variable missing",
        remediation = "Bind every declared media variable before rendering the prompt."
    )]
    PromptMissingMediaVariable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Media path was not a regular file.
    #[error("[WYRD_PROMPT_400_MEDIA_NOT_REGULAR_FILE] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_MEDIA_NOT_REGULAR_FILE",
        status = 400,
        title = "Media path is not a regular file",
        remediation = "Pass a regular local file path."
    )]
    PromptMediaNotRegularFile {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Media file exceeded the allowed byte limit.
    #[error("[WYRD_PROMPT_400_MEDIA_TOO_LARGE] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_MEDIA_TOO_LARGE",
        status = 400,
        title = "Media file too large",
        remediation = "Use a smaller media file or upload it to the provider and bind a file URI."
    )]
    PromptMediaTooLarge {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Media file extension could not be mapped to a supported MIME type.
    #[error("[WYRD_PROMPT_400_MEDIA_INVALID_EXTENSION] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_MEDIA_INVALID_EXTENSION",
        status = 400,
        title = "Media file extension is unsupported",
        remediation = "Use a supported image or document extension."
    )]
    PromptMediaInvalidExtension {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Media path helper IO failed.
    #[error("[WYRD_PROMPT_500_MEDIA_IO] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_500_MEDIA_IO",
        status = 500,
        title = "Media IO failure",
        remediation = "Inspect the OS error; usually missing path or permission denied."
    )]
    PromptMediaIo {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// PromptCard model string was empty.
    #[error("[WYRD_PROMPT_400_EMPTY_MODEL] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_EMPTY_MODEL",
        status = 400,
        title = "Prompt model is empty",
        remediation = "Set prompt.model to a non-empty provider model id."
    )]
    PromptEmptyModel {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// PromptCard JSON Schema response type was not an object schema.
    #[error("[WYRD_PROMPT_400_INVALID_RESPONSE_SCHEMA] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_INVALID_RESPONSE_SCHEMA",
        status = 400,
        title = "JsonSchema response_type schema is not an object",
        remediation = "The schema of ResponseType::JsonSchema must be a JSON object."
    )]
    PromptInvalidResponseSchema {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt output schema helper received an invalid shape.
    #[error("[WYRD_PROMPT_422_INVALID_OUTPUT_SCHEMA] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_422_INVALID_OUTPUT_SCHEMA",
        status = 422,
        title = "Invalid output schema",
        remediation = "Pass a dict[str, type], raw JSON Schema object, ResponseFormat, or pydantic BaseModel subclass."
    )]
    PromptInvalidOutputSchema {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt output schema helper needs pydantic for a class input.
    #[error("[WYRD_PROMPT_422_PYDANTIC_REQUIRED] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_422_PYDANTIC_REQUIRED",
        status = 422,
        title = "Pydantic required",
        remediation = "Install pydantic or use the stdlib dict[str, type] output schema path."
    )]
    PromptPydanticRequired {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// PromptCard codec extension was unsupported.
    #[error("[WYRD_PROMPT_400_LOADER_BAD_EXTENSION] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_LOADER_BAD_EXTENSION",
        status = 400,
        title = "Loader extension not supported",
        remediation = "Use .json, .yaml, or .yml."
    )]
    PromptLoaderBadExtension {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// PromptCard loader IO failed in an IO-owning crate.
    #[error("[WYRD_PROMPT_500_LOADER_IO] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_500_LOADER_IO",
        status = 500,
        title = "Loader IO failure",
        remediation = "Inspect the OS error; usually missing path or permission denied."
    )]
    PromptLoaderIo {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// PromptCard request serialization failed during validation.
    #[error("[WYRD_PROMPT_500_SERIALIZE_REQUEST] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_500_SERIALIZE_REQUEST",
        status = 500,
        title = "Serialize native request failed during validation",
        remediation = "The native request could not be serialized to JSON. Capture the spec and file an issue."
    )]
    PromptSerializeRequest {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Provider authentication failed at a prompt boundary.
    #[error("[WYRD_PROMPT_401_PROVIDER_AUTH] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_401_PROVIDER_AUTH",
        status = 401,
        title = "Provider authentication failed",
        remediation = "Check the provider credentials environment variables."
    )]
    PromptProviderAuth {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Provider rate-limited a prompt request.
    #[error("[WYRD_PROMPT_429_PROVIDER_RATE_LIMIT] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_429_PROVIDER_RATE_LIMIT",
        status = 429,
        title = "Provider rate limit",
        remediation = "Back off, lower concurrency, or upgrade provider tier."
    )]
    PromptProviderRateLimit {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Provider returned an upstream failure for a prompt request.
    #[error("[WYRD_PROMPT_502_PROVIDER_UPSTREAM] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_502_PROVIDER_UPSTREAM",
        status = 502,
        title = "Provider upstream error",
        remediation = "Retry with backoff; provider returned a 5xx."
    )]
    PromptProviderUpstream {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Provider prompt request timed out.
    #[error("[WYRD_PROMPT_504_PROVIDER_TIMEOUT] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_504_PROVIDER_TIMEOUT",
        status = 504,
        title = "Provider request timed out",
        remediation = "Retry; raise the per-request timeout if this is chronic."
    )]
    PromptProviderTimeout {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt request variant did not match the dialed provider.
    #[error("[WYRD_PROMPT_400_PROVIDER_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_PROVIDER_MISMATCH",
        status = 400,
        title = "Request shape did not match the dialed provider",
        remediation = "Pick the matching provider client or dispatch through the runtime registry."
    )]
    PromptProviderMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An authored Prompt field is invalid, unsupported, or mixes the
    /// portable and native forms.
    #[error("[WYRD_PROMPT_400_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_INVALID",
        status = 400,
        title = "Invalid Prompt field",
        remediation = "Fix the field named in details.field: author either portable system/messages/settings/response_format or native format/body, with provider and model once."
    )]
    PromptInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt model_settings object did not match the selected provider.
    #[error("[WYRD_PROMPT_400_SETTINGS_PROVIDER_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_SETTINGS_PROVIDER_MISMATCH",
        status = 400,
        title = "model_settings provider mismatch",
        remediation = "Pass the settings type for this provider, or pass a dict."
    )]
    PromptSettingsProviderMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt model_settings value failed to decode.
    #[error("[WYRD_PROMPT_400_SETTINGS_DECODE] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_400_SETTINGS_DECODE",
        status = 400,
        title = "model_settings decode failed",
        remediation = "Check model_settings field names and types; unknown fields are allowed and pass through."
    )]
    PromptSettingsDecode {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt render call omitted a declared variable.
    #[error("[WYRD_PROMPT_422_MISSING_VARIABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_422_MISSING_VARIABLE",
        status = 422,
        title = "Render variable missing",
        remediation = "Supply every declared variable when calling Prompt::render."
    )]
    PromptMissingVariable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt message handoff conversion is unsupported.
    #[error("[WYRD_PROMPT_501_UNSUPPORTED_HANDOFF] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_501_UNSUPPORTED_HANDOFF",
        status = 501,
        title = "Unsupported message conversion",
        remediation = "Use a same-provider handoff or convert manually."
    )]
    PromptUnsupportedHandoff {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt runtime response did not satisfy the response schema.
    #[error("[WYRD_PROMPT_422_RESPONSE_DECODE] {message}")]
    #[wyrd_error(
        code = "WYRD_PROMPT_422_RESPONSE_DECODE",
        status = 422,
        title = "Response did not match requested schema",
        remediation = "Inspect the provider response or relax the prompt response schema."
    )]
    PromptResponseDecode {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// AgentCard validation failed.
    #[error("[WYRD_AGENT_422_VALIDATION] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_VALIDATION",
        status = 422,
        title = "AgentCard validation failed",
        remediation = "Fix the Agent Card envelope, metadata, prompt reference, tools, or run_config fields."
    )]
    AgentValidation {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// AgentCard save or envelope projection is missing a name.
    #[error("[WYRD_AGENT_422_MISSING_NAME] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_MISSING_NAME",
        status = 422,
        title = "AgentCard name is missing",
        remediation = "Set a card name before saving or projecting the agent to a card envelope."
    )]
    AgentMissingName {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// AgentCard save or envelope projection is missing a version.
    #[error("[WYRD_AGENT_422_MISSING_VERSION] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_MISSING_VERSION",
        status = 422,
        title = "AgentCard version is missing",
        remediation = "Set a concrete semantic version before saving or projecting the agent to a card envelope."
    )]
    AgentMissingVersion {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Referenced Prompt Card was not available in the local prompt registry.
    #[error("[WYRD_AGENT_404_PROMPT_CARD] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_404_PROMPT_CARD",
        status = 404,
        title = "Prompt Card not found",
        remediation = "Load or register the referenced Prompt Card in the local prompt registry before resolving the agent."
    )]
    AgentPromptCardNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Runtime-local tool name was not found.
    #[error("[WYRD_AGENT_404_RUNTIME_LOCAL_TOOL_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_404_RUNTIME_LOCAL_TOOL_NOT_FOUND",
        status = 404,
        title = "Runtime-local tool not found",
        remediation = "Register the named tool in the local Skald tool registry before loading the Agent Card."
    )]
    AgentRuntimeLocalToolNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Runtime-local tool names cannot be durably registered yet.
    #[error("[WYRD_AGENT_422_RUNTIME_LOCAL_TOOLS_NOT_REGISTRABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_RUNTIME_LOCAL_TOOLS_NOT_REGISTRABLE",
        status = 422,
        title = "Runtime-local tools are not registrable",
        remediation = "Remove runtime-local tool names before registration; local save, load, and run remain available."
    )]
    AgentRuntimeLocalToolsNotRegistrable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Python callback returned a value that could not replace the target.
    #[error("[WYRD_AGENT_422_CALLBACK_RETURN_TYPE] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_CALLBACK_RETURN_TYPE",
        status = 422,
        title = "Callback returned wrong type",
        remediation = "Return None to continue, return a replacement value of the expected type, or raise an exception to abort the run."
    )]
    AgentCallbackReturnType {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Agent callback aborted the run.
    #[error("[WYRD_AGENT_499_CALLBACK_ABORTED] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_499_CALLBACK_ABORTED",
        status = 499,
        title = "Callback aborted run",
        remediation = "Inspect the callback exception and either return None to continue or return a valid replacement value."
    )]
    AgentCallbackAborted {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Agent loop history contains a provider message type mismatch.
    #[error("[WYRD_AGENT_422_LOOP_MESSAGE_TYPE] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_LOOP_MESSAGE_TYPE",
        status = 422,
        title = "Loop message type mismatch",
        remediation = "Re-render the conversation message against the active provider; loop messages must match the provider's message schema (OpenAi / Anthropic / Gemini / Custom)."
    )]
    AgentLoopMessageType {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Agent tool lookup found no registered tool with the requested name.
    #[error("[WYRD_AGENT_404_TOOL] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_404_TOOL",
        status = 404,
        title = "Tool not registered for agent",
        remediation = "Register the tool before running the agent or remove the tool call from the provider response."
    )]
    AgentToolNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The model requested a registered tool that is not attached to this agent.
    #[error("[WYRD_AGENT_404_TOOL_NOT_IN_AGENT] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_404_TOOL_NOT_IN_AGENT",
        status = 404,
        title = "Tool not attached to agent",
        remediation = "Attach the runtime-local tool to this agent or adjust the model response."
    )]
    AgentToolNotInAgent {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The agent's bound provider differs from the provider the rendered prompt targets.
    #[error("[WYRD_AGENT_409_PROVIDER_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_409_PROVIDER_MISMATCH",
        status = 409,
        title = "Provider mismatch",
        remediation = "Run the agent with a prompt targeting the same provider as the agent's resolved prompt."
    )]
    AgentProviderMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Agent-as-tool delegation exceeded the configured nesting depth.
    #[error("[WYRD_AGENT_412_DELEGATION_DEPTH] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_412_DELEGATION_DEPTH",
        status = 412,
        title = "Agent delegation depth exceeded",
        remediation = "Reduce nested agent-as-tool calls or restructure the workflow so the delegation chain stays within the cap."
    )]
    AgentDelegationDepth {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An agent constructor or method argument failed validation.
    #[error("[WYRD_AGENT_422_INVALID_ARGUMENT] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_INVALID_ARGUMENT",
        status = 422,
        title = "Invalid argument",
        remediation = "Correct the argument value; see details for the expected type or constraint."
    )]
    AgentInvalidArgument {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Prompt rendering or provider projection failed before the agent loop started.
    #[error("[WYRD_AGENT_422_PROMPT] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_PROMPT",
        status = 422,
        title = "Agent prompt rendering failed",
        remediation = "Inspect the prompt template and the variables passed to the agent run."
    )]
    AgentPromptRender {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A structured-output agent run ended without an accepted answer: the
    /// provider refused, or the final answer still violated its response
    /// schema when the iteration budget ran out.
    #[error("[WYRD_AGENT_422_STRUCTURED_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_STRUCTURED_INVALID",
        status = 422,
        title = "Structured response invalid",
        remediation = "The model refused, or did not correct its answer within the Agent's iteration budget; simplify the response schema, clarify the Prompt, choose a model that follows structured output, or raise max_iterations."
    )]
    AgentStructuredInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Tool argument validation rejected a provider-emitted call payload.
    #[error("[WYRD_AGENT_422_TOOL_ARGS] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_422_TOOL_ARGS",
        status = 422,
        title = "Tool arguments invalid",
        remediation = "Adjust the provider-emitted tool arguments to match the tool input schema."
    )]
    AgentToolArgs {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A user-supplied agent callback panicked during the run.
    #[error("[WYRD_AGENT_500_CALLBACK_PANIC] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_500_CALLBACK_PANIC",
        status = 500,
        title = "User-supplied callback panicked",
        remediation = "Inspect the panic payload and fix the callback implementation; callbacks must not panic."
    )]
    AgentCallbackPanic {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The agent journal backend refused an event append.
    #[error("[WYRD_AGENT_500_JOURNAL] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_500_JOURNAL",
        status = 500,
        title = "Journal append failed",
        remediation = "Inspect the journal backend; for the no-op journal this should never fire."
    )]
    AgentJournalAppend {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The bounded agent loop reached its iteration cap without terminating.
    #[error("[WYRD_AGENT_500_MAX_ITERATIONS] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_500_MAX_ITERATIONS",
        status = 500,
        title = "Agent exceeded max iterations",
        remediation = "Raise the run's max_iterations or adjust the agent prompt and tools so the loop can terminate."
    )]
    AgentMaxIterations {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A model-provider call made on behalf of the agent failed.
    #[error("[WYRD_AGENT_502_PROVIDER] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_502_PROVIDER",
        status = 502,
        title = "Provider call failed",
        remediation = "Inspect the provider backend and retry once it is healthy."
    )]
    AgentProviderCall {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The agent run exceeded its configured wall-clock timeout.
    #[error("[WYRD_AGENT_504_TIMEOUT] {message}")]
    #[wyrd_error(
        code = "WYRD_AGENT_504_TIMEOUT",
        status = 504,
        title = "Agent run exceeded configured timeout",
        remediation = "Increase the run timeout or reduce iteration count and tool latency."
    )]
    AgentTimeout {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Session memory could not append a conversation turn.
    #[error("[WYRD_SESSION_500_APPEND] {message}")]
    #[wyrd_error(
        code = "WYRD_SESSION_500_APPEND",
        status = 500,
        title = "Session memory append failed",
        remediation = "Inspect the session backend and ensure the caller has write permission for the session."
    )]
    SessionAppendFailed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Session memory could not fetch the recent conversation turns.
    #[error("[WYRD_SESSION_500_RECENT] {message}")]
    #[wyrd_error(
        code = "WYRD_SESSION_500_RECENT",
        status = 500,
        title = "Session memory recent fetch failed",
        remediation = "Inspect the session backend; ensure it is reachable and the session id exists."
    )]
    SessionRecentFailed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A tool declaration failed name, description, or JSON-schema validation.
    #[error("[WYRD_TOOL_400_INVALID_SCHEMA] {message}")]
    #[wyrd_error(
        code = "WYRD_TOOL_400_INVALID_SCHEMA",
        status = 400,
        title = "Tool declaration malformed",
        remediation = "Inspect the tool declaration name, description, and JSON input schema."
    )]
    ToolInvalidSchema {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Tool resolution found no registered tool with the requested name.
    #[error("[WYRD_TOOL_404_NOT_REGISTERED] {message}")]
    #[wyrd_error(
        code = "WYRD_TOOL_404_NOT_REGISTERED",
        status = 404,
        title = "Tool name not registered",
        remediation = "Register the tool before resolving it, or check the name against the registry's available tools."
    )]
    ToolNotRegistered {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Tool registration collided with a name the registry already holds.
    #[error("[WYRD_TOOL_409_NAME_TAKEN] {message}")]
    #[wyrd_error(
        code = "WYRD_TOOL_409_NAME_TAKEN",
        status = 409,
        title = "Tool name already registered",
        remediation = "Pick a unique tool name or clear the registry before registering the replacement."
    )]
    ToolNameTaken {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Provider-emitted JSON did not deserialize into the tool's declared input type.
    #[error("[WYRD_TOOL_422_INPUT] {message}")]
    #[wyrd_error(
        code = "WYRD_TOOL_422_INPUT",
        status = 422,
        title = "Tool invocation input did not match the declared input schema",
        remediation = "Adjust the tool call arguments to match the schema the tool declares."
    )]
    ToolInvalidInput {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The tool implementation itself failed while executing an invocation.
    #[error("[WYRD_TOOL_500_CALL] {message}")]
    #[wyrd_error(
        code = "WYRD_TOOL_500_CALL",
        status = 500,
        title = "Tool invocation failed during execution",
        remediation = "Check the tool's underlying cause and fix the tool implementation or its inputs."
    )]
    ToolInvocationFailed {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Tool output failed JSON serialization after a successful invocation.
    #[error("[WYRD_TOOL_500_OUTPUT] {message}")]
    #[wyrd_error(
        code = "WYRD_TOOL_500_OUTPUT",
        status = 500,
        title = "Tool output could not be serialized to JSON",
        remediation = "Ensure the tool output type serializes to a JSON-compatible value."
    )]
    ToolOutputSerialization {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Runtime dispatch found no provider client registered for the request target.
    #[error("[WYRD_RUNTIME_404_PROVIDER] {message}")]
    #[wyrd_error(
        code = "WYRD_RUNTIME_404_PROVIDER",
        status = 404,
        title = "Provider not registered in the runtime",
        remediation = "Register a provider client for the requested provider before dispatching the request."
    )]
    RuntimeProviderNotRegistered {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Provider output failed validation against the prompt's response schema.
    #[error("[WYRD_RUNTIME_422_RESPONSE_DECODE] {message}")]
    #[wyrd_error(
        code = "WYRD_RUNTIME_422_RESPONSE_DECODE",
        status = 422,
        title = "Provider response did not match the prompt schema",
        remediation = "Inspect the provider output against the prompt's declared response schema."
    )]
    RuntimeResponseDecode {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Server is not ready to serve requests.
    #[error("[WYRD_SERVER_503_NOT_READY] {message}")]
    #[wyrd_error(
        code = "WYRD_SERVER_503_NOT_READY",
        status = 503,
        title = "Server not ready",
        remediation = "Wait for readiness probes to recover; check the `details.checks` object for the failing component and reason code."
    )]
    ServerNotReady {
        /// Human-readable error message.
        message: String,
        /// Structured probe detail payload.
        details: serde_json::Value,
    },
    /// Server is shedding load to protect in-flight requests.
    #[error("[WYRD_SERVER_503_SERVICE_UNAVAILABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
        status = 503,
        title = "Service unavailable",
        remediation = "Retry with exponential backoff; the server is shedding load to protect inflight requests."
    )]
    ServiceUnavailable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Server's per-request timeout was exceeded.
    #[error("[WYRD_SERVER_504_REQUEST_TIMEOUT] {message}")]
    #[wyrd_error(
        code = "WYRD_SERVER_504_REQUEST_TIMEOUT",
        status = 504,
        title = "Request timeout",
        remediation = "Reduce the request size or split the operation; the server's per-request timeout was exceeded."
    )]
    RequestTimeout {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Request body exceeds the configured size limit.
    #[error("[WYRD_SPEC_413_PAYLOAD_TOO_LARGE] {message}")]
    #[wyrd_error(
        code = "WYRD_SPEC_413_PAYLOAD_TOO_LARGE",
        status = 413,
        title = "Payload too large",
        remediation = "Reduce the request body size and retry."
    )]
    PayloadTooLarge {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Test harness failed to start.
    #[error("[WYRD_TESTING_500_HARNESS_START] {message}")]
    #[wyrd_error(
        code = "WYRD_TESTING_500_HARNESS_START",
        status = 500,
        title = "Test harness failed to start",
        remediation = "Check the test fixture logs"
    )]
    HarnessStart {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Test harness failed to bind listener.
    #[error("[WYRD_TESTING_500_HARNESS_BOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_TESTING_500_HARNESS_BOUND",
        status = 500,
        title = "Test harness failed to bind listener",
        remediation = "Check the port availability"
    )]
    HarnessBound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Test harness failed to bootstrap default principal.
    #[error("[WYRD_TESTING_500_HARNESS_BOOTSTRAP] {message}")]
    #[wyrd_error(
        code = "WYRD_TESTING_500_HARNESS_BOOTSTRAP",
        status = 500,
        title = "Test harness failed to bootstrap default principal",
        remediation = "Check the role configuration"
    )]
    HarnessBootstrap {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },

    // --- WYRD_CFG_* — workspace config (wyrd.toml) ---
    /// `wyrd.toml` failed TOML syntax parsing or file IO.
    ///
    /// `details` JSON: `{ "path": <absolute path or "<cwd>">, "source":
    /// "toml" | "io" }`.
    #[error("[WYRD_CFG_400_INVALID_TOML] {message}")]
    #[wyrd_error(
        code = "WYRD_CFG_400_INVALID_TOML",
        status = 400,
        title = "wyrd.toml failed TOML syntax parse",
        remediation = "Check the TOML syntax in your wyrd.toml file, or the file path if the read itself failed."
    )]
    CfgInvalidToml {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload (`{ path, source }`).
        details: serde_json::Value,
    },

    /// `wyrd.toml` deserialized but failed the typed schema (unknown
    /// field, invalid validated newtype value, lowercase `[kind.x]`,
    /// unknown `CardKind`, etc.).
    ///
    /// `details` JSON: `{ "path": <abs>, "serde_message": <raw> }`.
    #[error("[WYRD_CFG_400_SCHEMA_MISMATCH] {message}")]
    #[wyrd_error(
        code = "WYRD_CFG_400_SCHEMA_MISMATCH",
        status = 400,
        title = "wyrd.toml schema mismatch",
        remediation = "Compare the file against the documented wyrd.toml schema in architecture/wyrd-design.md."
    )]
    CfgSchemaMismatch {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload (`{ path, serde_message }`).
        details: serde_json::Value,
    },

    /// `name` set under `[defaults]` or any `[kind.<X>]` table.
    ///
    /// `details` JSON: `{ "table": "[defaults]" | "[kind.Model]" | … }`.
    #[error("[WYRD_CFG_400_NAME_DEFAULT_REJECTED] {message}")]
    #[wyrd_error(
        code = "WYRD_CFG_400_NAME_DEFAULT_REJECTED",
        status = 400,
        title = "wyrd.toml cannot default `name`",
        remediation = "Remove the `name` key from [defaults] or [kind.<X>]. Every card must author its own name."
    )]
    CfgNameDefaultRejected {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload (`{ table }`).
        details: serde_json::Value,
    },

    /// Structural validation rejected a client configuration field.
    #[error("[WYRD_CLIENT_400_CONFIG_INVALID] {message}")]
    #[wyrd_error(
        code = "WYRD_CLIENT_400_CONFIG_INVALID",
        status = 400,
        title = "Client configuration is invalid",
        remediation = "Correct the client configuration field named in details and rebuild the client."
    )]
    ClientConfigInvalid {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The client credential chain produced no usable credential.
    #[error("[WYRD_CLIENT_401_NO_CREDENTIALS] {message}")]
    #[wyrd_error(
        code = "WYRD_CLIENT_401_NO_CREDENTIALS",
        status = 401,
        title = "No client credentials available",
        remediation = "Set WYRD_ACCESS_TOKEN, WYRD_WORKLOAD_TOKEN with WYRD_TENANT, or WYRD_API_KEY, pass an explicit client credential, or add a default api_key to the Wyrd credentials file."
    )]
    ClientNoCredentials {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The saved user login selected for this server and tenant cannot be
    /// used: the selector names no saved login, the credential file is unsafe
    /// or corrupt, the login was removed, or the server refused its renewal.
    #[error("[WYRD_CLIENT_401_SAVED_LOGIN_UNUSABLE] {message}")]
    #[wyrd_error(
        code = "WYRD_CLIENT_401_SAVED_LOGIN_UNUSABLE",
        status = 401,
        title = "Saved user login cannot be used",
        remediation = "Run `wyrd auth login --server <url> --tenant <tenant>` again, select the intended tenant with the client tenant option or WYRD_TENANT, or pass an explicit credential. The details reason names the failure."
    )]
    ClientSavedLoginUnusable {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload (`{ reason }`).
        details: serde_json::Value,
    },
    /// A sealed batch, or a single row, cannot fit under the client's max_message_bytes.
    #[error("[WYRD_CLIENT_413_PAYLOAD_TOO_LARGE] {message}")]
    #[wyrd_error(
        code = "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE",
        status = 413,
        title = "Sealed batch exceeds the client message ceiling",
        remediation = "Reduce the row or batch size, or raise max_message_bytes within the server's accepted ceiling."
    )]
    ClientPayloadTooLarge {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A query result row failed to deserialize into the caller's row type.
    #[error("[WYRD_CLIENT_422_ROW_DESERIALIZATION] {message}")]
    #[wyrd_error(
        code = "WYRD_CLIENT_422_ROW_DESERIALIZATION",
        status = 422,
        title = "Query row deserialization failed",
        remediation = "Align the caller's row type with the columns and types the query selects."
    )]
    ClientRowDeserialization {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The bounded client ingestion queue could not accept a record now.
    ///
    /// Admission is immediate and all-or-none, so a refused record admitted
    /// no row and may be resubmitted whole.
    #[error("[WYRD_CLIENT_429_QUEUE_FULL] {message}")]
    #[wyrd_error(
        code = "WYRD_CLIENT_429_QUEUE_FULL",
        status = 429,
        title = "Client ingestion queue is saturated",
        remediation = "No row of the refused record was admitted: flush or back off, then resubmit the same record. Sustained refusals mean the producer outpaces delivery; every refusal bumps the drop counter."
    )]
    ClientQueueFull {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// The client transport could not reach the server; DNS, TCP, TLS, or connect failed.
    #[error("[WYRD_CLIENT_503_TRANSPORT_DOWN] {message}")]
    #[wyrd_error(
        code = "WYRD_CLIENT_503_TRANSPORT_DOWN",
        status = 503,
        title = "Client transport is unavailable",
        remediation = "Verify the endpoint, DNS, TLS material, and network reachability, then retry once the transport recovers."
    )]
    ClientTransportDown {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A flush or shutdown drain could not finish its in-flight send before the deadline.
    #[error("[WYRD_CLIENT_504_FLUSH_TIMEOUT] {message}")]
    #[wyrd_error(
        code = "WYRD_CLIENT_504_FLUSH_TIMEOUT",
        status = 504,
        title = "Client flush exceeded its drain deadline",
        remediation = "Increase flush_timeout_ms or reduce the in-flight batch size so the drain can complete."
    )]
    ClientFlushTimeout {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A saved analytics asset or revision does not exist, or the caller may not read its definition.
    #[error("[WYRD_ANALYTICS_404_ASSET_NOT_FOUND] {message}")]
    #[wyrd_error(
        code = "WYRD_ANALYTICS_404_ASSET_NOT_FOUND",
        status = 404,
        title = "Analytics asset not found",
        remediation = "Check the asset id and revision; ask its maintainer or a tenant asset manager to share it if it should be visible."
    )]
    AnalyticsAssetNotFound {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A save named a base revision that is no longer the asset's current revision.
    #[error("[WYRD_ANALYTICS_409_REVISION_CONFLICT] {message}")]
    #[wyrd_error(
        code = "WYRD_ANALYTICS_409_REVISION_CONFLICT",
        status = 409,
        title = "Analytics asset revision conflict",
        remediation = "Nothing was saved. Read details.current_revision, merge your draft onto it, then save again with that base_revision, or save your draft as a copy."
    )]
    AnalyticsRevisionConflict {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// A saved query, chart, or dashboard definition is structurally invalid; nothing was executed or saved.
    #[error("[WYRD_ANALYTICS_400_INVALID_DEFINITION] {message}")]
    #[wyrd_error(
        code = "WYRD_ANALYTICS_400_INVALID_DEFINITION",
        status = 400,
        title = "Invalid analytics definition",
        remediation = "Fix the field named in details.field so the definition matches the published analytics schema, then retry."
    )]
    AnalyticsInvalidDefinition {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// Sharing or placing an asset would expose a referenced asset the recipient cannot read.
    #[error("[WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY] {message}")]
    #[wyrd_error(
        code = "WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY",
        status = 409,
        title = "Analytics asset has a private dependency",
        remediation = "Share each asset in details.dependencies with the same recipient first, or retry with include_dependencies when you manage them; nothing was granted."
    )]
    AnalyticsPrivateDependency {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
    /// An archived asset cannot be newly placed, referenced, or edited.
    #[error("[WYRD_ANALYTICS_409_ASSET_ARCHIVED] {message}")]
    #[wyrd_error(
        code = "WYRD_ANALYTICS_409_ASSET_ARCHIVED",
        status = 409,
        title = "Analytics asset is archived",
        remediation = "Existing references keep working. Copy the archived revision to a new asset and reference the copy instead."
    )]
    AnalyticsAssetArchived {
        /// Human-readable error message.
        message: String,
        /// Structured detail payload.
        details: serde_json::Value,
    },
}

impl WyrdError {
    /// Return the typed RFC 9457 problem value for this error.
    ///
    /// # Panics
    ///
    /// Panics if the problem document does not round-trip, which the derive guarantees.
    #[must_use]
    pub fn problem(&self) -> WyrdProblem {
        serde_json::from_value(self.as_problem_json())
            .expect("WyrdError problem JSON must match WyrdProblem")
    }

    /// RFC 9457 JSON problem payload.
    #[must_use]
    pub fn as_problem_json(&self) -> serde_json::Value {
        let (message, details) = self.message_details();
        serde_json::json!({
            "type": format!("https://wyrd.dev/problems/{}", self.code()),
            "title": self.title(),
            "status": self.status(),
            "detail": message,
            "code": self.code(),
            "details": details,
            "remediation": self.remediation(),
        })
    }

    /// The human message and structured details the problem-json body carries.
    ///
    /// Every `message`/`details` variant, including each new SDK Bifrost
    /// lifecycle and observation variant, must be listed here so its body is
    /// built from one place; the wrapped `Storage` and `Vala` errors render
    /// their own `Display` text and serialized value instead.
    pub(crate) fn message_details(&self) -> (Cow<'_, str>, serde_json::Value) {
        match self {
            Self::Validation { message, details }
            | Self::LoaderIo { message, details }
            | Self::LoaderYamlSyntax { message, details }
            | Self::LoaderInvalidEnvelope { message, details }
            | Self::LoaderPathEscape { message, details }
            | Self::LoaderPathAbsoluteAdvisory { message, details }
            | Self::LoaderConfigLoadFailed { message, details }
            | Self::NotFound { message, details }
            | Self::Conflict { message, details }
            | Self::Internal { message, details }
            | Self::UpstreamFailure { message, details }
            | Self::Timeout { message, details }
            | Self::Unauthenticated { message, details }
            | Self::TokenExpired { message, details }
            | Self::InvalidToken { message, details }
            | Self::BadTokenFormat { message, details }
            | Self::UnsupportedGrantType { message, details }
            | Self::InvalidState { message, details }
            | Self::OriginRefused { message, details }
            | Self::MethodUnavailable { message, details }
            | Self::PasswordInvalid { message, details }
            | Self::PasswordAttempts { message, details }
            | Self::SignupAttempts { message, details }
            | Self::SignInAttempts { message, details }
            | Self::EmailAttempts { message, details }
            | Self::SignupWorkspaceLimit { message, details }
            | Self::SignupChallenge { message, details }
            | Self::OneTimeCodeInvalid { message, details }
            | Self::RecentLoginRequired { message, details }
            | Self::WorkspaceDeleting { message, details }
            | Self::DeviceAuthorization { message, details }
            | Self::InvalidNonce { message, details }
            | Self::RefreshReused { message, details }
            | Self::RefreshRevoked { message, details }
            | Self::DelegationDepthExceededIssue { message, details }
            | Self::UnrepresentableDelegation { message, details }
            | Self::PrincipalKindCardKindMismatch { message, details }
            | Self::InvalidCardRefVersion { message, details }
            | Self::CredentialRevoked { message, details }
            | Self::ApiKeyInvalid { message, details }
            | Self::InvalidCardRef { message, details }
            | Self::CardScopeTooLarge { message, details }
            | Self::WorkloadUidRefused { message, details }
            | Self::WorkloadContextRequired { message, details }
            | Self::SignedWorkloadMismatch { message, details }
            | Self::WorkloadBindingConflict { message, details }
            | Self::DelegationDepthExceededVerify { message, details }
            | Self::PrincipalNotFound { message, details }
            | Self::AdminConflict { message, details }
            | Self::MemberLimitReached { message, details }
            | Self::SubscriptionUnpaid { message, details }
            | Self::AdminNotFound { message, details }
            | Self::HumanConnectionRequired { message, details }
            | Self::ConnectionConflict { message, details }
            | Self::ConnectionNotTested { message, details }
            | Self::UnsupportedClientAuth { message, details }
            | Self::GatewayInvalidConfiguration { message, details }
            | Self::GatewayResourceNotFound { message, details }
            | Self::RumInvalidRequest { message, details }
            | Self::RumNotFound { message, details }
            | Self::GatewayResourceConflict { message, details }
            | Self::GatewayInvalidRequest { message, details }
            | Self::GatewayModelUnavailable { message, details }
            | Self::GatewayCostUnbounded { message, details }
            | Self::GatewayLimitExceeded { message, details }
            | Self::GatewayBudgetExceeded { message, details }
            | Self::ResourceBudgetExceeded { message, details }
            | Self::GatewayUpstreamUnavailable { message, details }
            | Self::GatewayDeadlineExceeded { message, details }
            | Self::AuthVerifyUnavailable { message, details }
            | Self::AuthorizationUnavailable { message, details }
            | Self::PlatformTelemetryUnavailable { message, details }
            | Self::DiscoveryUnavailable { message, details }
            | Self::MissingRequiredField { message, details }
            | Self::PermissionUnauthenticated { message, details }
            | Self::PermissionDeniedRbac { message, details }
            | Self::RoleCorrupt { message, details }
            | Self::BuiltinRoleImmutableName { message, details }
            | Self::QueryInvalidSyntax { message, details }
            | Self::QueryInvalidField { message, details }
            | Self::QueryTooComplex { message, details }
            | Self::SourceValidation { message, details }
            | Self::OriginValidation { message, details }
            | Self::DataValidation { message, details }
            | Self::DataUnknownDataType { message, details }
            | Self::DataInvalidSplitRule { message, details }
            | Self::DataTargetColumnUnknown { message, details }
            | Self::DataInvalidInterfaceOption { message, details }
            | Self::DataInterfaceMetadataRequired { message, details }
            | Self::DriftValidation { message, details }
            | Self::DriftSignalMethodMismatch { message, details }
            | Self::DriftProfileRequired { message, details }
            | Self::ModelUnknownModelType { message, details }
            | Self::ModelValidation { message, details }
            | Self::ModelMissingSignature { message, details }
            | Self::ModelDtypeNormalizeFailed { message, details }
            | Self::ModelShapeInvalid { message, details }
            | Self::ModelHfRevisionInvalid { message, details }
            | Self::ModelHfTaskMissing { message, details }
            | Self::ModelCustomLoaderInvalid { message, details }
            | Self::ModelSerializerUnavailable { message, details }
            | Self::PromptInvalidVariableName { message, details }
            | Self::PromptUndeclaredMediaPlaceholder { message, details }
            | Self::PromptMediaPlaceholderNotIsolated { message, details }
            | Self::PromptMediaInSystemMessage { message, details }
            | Self::PromptUnsupportedMediaForProvider { message, details }
            | Self::PromptInvalidMediaType { message, details }
            | Self::PromptMissingMediaVariable { message, details }
            | Self::PromptMediaNotRegularFile { message, details }
            | Self::PromptMediaTooLarge { message, details }
            | Self::PromptMediaInvalidExtension { message, details }
            | Self::PromptMediaIo { message, details }
            | Self::PromptEmptyModel { message, details }
            | Self::PromptInvalidResponseSchema { message, details }
            | Self::PromptInvalidOutputSchema { message, details }
            | Self::PromptPydanticRequired { message, details }
            | Self::PromptLoaderBadExtension { message, details }
            | Self::PromptLoaderIo { message, details }
            | Self::PromptSerializeRequest { message, details }
            | Self::PromptProviderAuth { message, details }
            | Self::PromptProviderRateLimit { message, details }
            | Self::PromptProviderUpstream { message, details }
            | Self::PromptProviderTimeout { message, details }
            | Self::PromptProviderMismatch { message, details }
            | Self::PromptSettingsProviderMismatch { message, details }
            | Self::PromptSettingsDecode { message, details }
            | Self::PromptMissingVariable { message, details }
            | Self::PromptUnsupportedHandoff { message, details }
            | Self::PromptResponseDecode { message, details }
            | Self::PromptInvalid { message, details }
            | Self::AgentValidation { message, details }
            | Self::AgentMissingName { message, details }
            | Self::AgentMissingVersion { message, details }
            | Self::AgentPromptCardNotFound { message, details }
            | Self::AgentRuntimeLocalToolNotFound { message, details }
            | Self::AgentRuntimeLocalToolsNotRegistrable { message, details }
            | Self::AgentCallbackReturnType { message, details }
            | Self::AgentCallbackAborted { message, details }
            | Self::AgentLoopMessageType { message, details }
            | Self::CfgInvalidToml { message, details }
            | Self::CfgSchemaMismatch { message, details }
            | Self::CfgNameDefaultRejected { message, details }
            | Self::RegistryInvalidCardSpec { message, details }
            | Self::SdkUnhydratedArtifact { message, details }
            | Self::SdkRuntimeHydrationFailed { message, details }
            | Self::SdkInvalidStateBundle { message, details }
            | Self::SdkUnknownAlias { message, details }
            | Self::SdkUnknownVerifier { message, details }
            | Self::SdkVerificationWaitTimedOut { message, details }
            | Self::SdkVerificationCancelled { message, details }
            | Self::SdkVerificationDataInvalid { message, details }
            | Self::SdkBifrostAlreadyStarted { message, details }
            | Self::SdkTelemetryProviderExists { message, details }
            | Self::SdkStateConfigFrozen { message, details }
            | Self::SdkTelemetryFlushTimeout { message, details }
            | Self::SdkTelemetryFlushFailed { message, details }
            | Self::SdkBifrostClosed { message, details }
            | Self::SdkInvalidObservation { message, details }
            | Self::SdkCardKindMismatch { message, details }
            | Self::RegistryInvalidVersionBlock { message, details }
            | Self::RegistrySpecTooLarge { message, details }
            | Self::RegistryVersionRequired { message, details }
            | Self::RegistryListLimitOutOfRange { message, details }
            | Self::RegistryCardRefUidNotResolvableHere { message, details }
            | Self::RegistryRequirementNotResolvableHere { message, details }
            | Self::RegistryCardNotFound { message, details }
            | Self::RegistryUnresolvedDependency { message, details }
            | Self::RegistryVersionConflict { message, details }
            | Self::RegistrySpecDrift { message, details }
            | Self::RegistryRepositorySelectionConflict { message, details }
            | Self::RegistryRepositoryIdentityConflict { message, details }
            | Self::RegistryRepositoryIdentityMissing { message, details }
            | Self::RegistryUnavailable { message, details }
            | Self::RegistryDependencyCycle { message, details }
            | Self::RegistryUnresolvedInlineReference { message, details }
            | Self::RegistryHeavyArtifactNotSoleSubmission { message, details }
            | Self::RegistryUnresolvedPathRef { message, details }
            | Self::RegistryIdempotencyKeyRequired { message, details }
            | Self::RegistryIdempotencyKeyInvalid { message, details }
            | Self::RegistryManifestHashMismatch { message, details }
            | Self::RegistryInvalidArtifactPath { message, details }
            | Self::RegistryUploadInterrupted { message, details }
            | Self::RegistryCursorMismatch { message, details }
            | Self::RegistryIdempotencyConflict { message, details }
            | Self::RegistryOperationExpired { message, details }
            | Self::RegistryArtifactVerifyFailed { message, details }
            | Self::SpecDuplicateVerificationBinding { message, details }
            | Self::SpecDuplicateSubmission { message, details }
            | Self::SpecInvalidVerifierRefKind { message, details }
            | Self::SpecDuplicateBindingOperator { message, details }
            | Self::VerificationBindingNotFound { message, details }
            | Self::VerificationExecutionNotFound { message, details }
            | Self::VerificationPublicationNotFound { message, details }
            | Self::VerificationInvalidTarget { message, details }
            | Self::VerificationInvalidWindow { message, details }
            | Self::VerificationNotReady { message, details }
            | Self::VerificationInputInvalid { message, details }
            | Self::VerificationInputTooLarge { message, details }
            | Self::VerificationTargetNotFound { message, details }
            | Self::VerificationBaselineNotReady { message, details }
            | Self::VerificationBaselineLegacy { message, details }
            | Self::VerificationSnapshotIncomplete { message, details }
            | Self::VerificationInputIncompatible { message, details }
            | Self::VerificationInputUnsupported { message, details }
            | Self::VerificationEvidenceUnmatched { message, details }
            | Self::VerificationEvidenceConflict { message, details }
            | Self::VerificationApprovalNotFound { message, details }
            | Self::VerificationApprovalNotPending { message, details }
            | Self::VerificationFindingNotFound { message, details }
            | Self::VerificationFeedbackConflict { message, details }
            | Self::VerificationDependencyFailed { message, details }
            | Self::VerificationToolBudgetExceeded { message, details }
            | Self::VerificationExecutionTimedOut { message, details }
            | Self::VerificationStagingFull { message, details }
            | Self::VerificationWrongTarget { message, details }
            | Self::SpecInvalidOperator { message, details }
            | Self::SpecOperatorConnectionUnavailable { message, details }
            | Self::SpecDestinationUnavailable { message, details }
            | Self::DestinationNotFound { message, details }
            | Self::DestinationConflict { message, details }
            | Self::DestinationInUse { message, details }
            | Self::DestinationTestAttempts { message, details }
            | Self::OperatorConnectionNotFound { message, details }
            | Self::OperatorConnectionConflict { message, details }
            | Self::OperatorConnectionInvalid { message, details }
            | Self::OperatorKeyUnavailable { message, details }
            | Self::GithubNotConfigured { message, details }
            | Self::GithubUnavailable { message, details }
            | Self::GithubNotConnected { message, details }
            | Self::GithubConnectionRefused { message, details }
            | Self::GithubConnectionConflict { message, details }
            | Self::ExperimentRunNotFound { message, details }
            | Self::ExperimentInvalidInput { message, details }
            | Self::ExperimentParameterConflict { message, details }
            | Self::ExperimentRunClosed { message, details }
            | Self::ExperimentStatusConflict { message, details }
            | Self::ExperimentRequestConflict { message, details }
            | Self::GithubRepositoryInaccessible { message, details }
            | Self::GithubWebhookRefused { message, details }
            | Self::GithubRequestInvalid { message, details }
            | Self::GithubPullRequestNotReviewable { message, details }
            | Self::SpecTriggerActivationMismatch { message, details }
            | Self::SpecInvalidServiceComponentKind { message, details }
            | Self::SpecUnboundVerifierPeer { message, details }
            | Self::TsHeavyUploadDeferred { message, details }
            | Self::PrincipalOrphaned { message, details }
            | Self::ServerNotReady { message, details }
            | Self::ServiceUnavailable { message, details }
            | Self::RequestTimeout { message, details }
            | Self::PayloadTooLarge { message, details }
            | Self::HarnessStart { message, details }
            | Self::HarnessBound { message, details }
            | Self::HarnessBootstrap { message, details }
            | Self::AgentToolNotFound { message, details }
            | Self::AgentToolNotInAgent { message, details }
            | Self::AgentProviderMismatch { message, details }
            | Self::AgentDelegationDepth { message, details }
            | Self::AgentInvalidArgument { message, details }
            | Self::AgentPromptRender { message, details }
            | Self::AgentStructuredInvalid { message, details }
            | Self::AgentToolArgs { message, details }
            | Self::AgentCallbackPanic { message, details }
            | Self::AgentJournalAppend { message, details }
            | Self::AgentMaxIterations { message, details }
            | Self::AgentProviderCall { message, details }
            | Self::AgentTimeout { message, details }
            | Self::SessionAppendFailed { message, details }
            | Self::SessionRecentFailed { message, details }
            | Self::ToolInvalidSchema { message, details }
            | Self::ToolNotRegistered { message, details }
            | Self::ToolNameTaken { message, details }
            | Self::ToolInvalidInput { message, details }
            | Self::ToolInvocationFailed { message, details }
            | Self::ToolOutputSerialization { message, details }
            | Self::RuntimeProviderNotRegistered { message, details }
            | Self::RuntimeResponseDecode { message, details }
            | Self::ClientConfigInvalid { message, details }
            | Self::ClientNoCredentials { message, details }
            | Self::ClientSavedLoginUnusable { message, details }
            | Self::ClientPayloadTooLarge { message, details }
            | Self::ClientRowDeserialization { message, details }
            | Self::ClientQueueFull { message, details }
            | Self::ClientTransportDown { message, details }
            | Self::ClientFlushTimeout { message, details }
            | Self::AnalyticsAssetNotFound { message, details }
            | Self::AnalyticsRevisionConflict { message, details }
            | Self::AnalyticsInvalidDefinition { message, details }
            | Self::AnalyticsPrivateDependency { message, details }
            | Self::AnalyticsAssetArchived { message, details } => {
                (Cow::Borrowed(message.as_str()), details.clone())
            }
            Self::Storage { error } => (
                Cow::Owned(error.to_string()),
                serde_json::to_value(error).unwrap_or_else(|_| serde_json::json!({})),
            ),
            Self::Vala { error } => (
                Cow::Owned(error.to_string()),
                serde_json::to_value(error).unwrap_or_else(|_| serde_json::json!({})),
            ),
        }
    }

    /// Creates an internal error that preserves the source Skald code.
    #[must_use]
    pub fn internal_from_skald(code: &'static str, message: String) -> Self {
        Self::Internal {
            message,
            details: serde_json::json!({ "skald_code": code }),
        }
    }

    /// Construct [`WyrdError::Internal`].
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
            details: serde_json::json!({}),
        }
    }

    /// Construct [`WyrdError::RegistryInvalidCardSpec`].
    #[must_use]
    pub fn registry_invalid_card_spec(message: impl Into<String>) -> Self {
        Self::RegistryInvalidCardSpec {
            message: message.into(),
            details: serde_json::json!({}),
        }
    }

    /// Construct [`WyrdError::RegistryInvalidVersionBlock`].
    #[must_use]
    pub fn registry_invalid_version_block(message: impl Into<String>) -> Self {
        Self::RegistryInvalidVersionBlock {
            message: message.into(),
            details: serde_json::json!({}),
        }
    }

    /// Construct [`WyrdError::RegistrySpecTooLarge`].
    #[must_use]
    pub fn registry_spec_too_large(actual: usize, limit: usize) -> Self {
        Self::RegistrySpecTooLarge {
            message: format!("spec is {actual} bytes, exceeds {limit} byte limit"),
            details: serde_json::json!({ "actual": actual, "limit": limit }),
        }
    }

    /// Construct [`WyrdError::RegistryVersionRequired`].
    #[must_use]
    pub fn registry_version_required(message: impl Into<String>) -> Self {
        Self::RegistryVersionRequired {
            message: message.into(),
            details: serde_json::json!({}),
        }
    }

    /// Construct [`WyrdError::QueryInvalidSyntax`].
    #[must_use]
    pub fn query_invalid_syntax(
        message: impl Into<String>,
        offset: usize,
        expected: impl Into<String>,
        found: impl Into<String>,
    ) -> Self {
        Self::QueryInvalidSyntax {
            message: message.into(),
            details: serde_json::json!({
                "offset": offset,
                "expected": expected.into(),
                "found": found.into(),
            }),
        }
    }

    /// Construct [`WyrdError::QueryInvalidField`] with the empty-group reason.
    #[must_use]
    pub fn query_empty_group() -> Self {
        Self::QueryInvalidField {
            message: "empty boolean group (and/or with no children)".into(),
            details: serde_json::json!({ "reason": "empty_group" }),
        }
    }

    /// Construct [`WyrdError::QueryInvalidField`] with full type/field context.
    #[must_use]
    pub fn query_invalid_field_detail(
        message: impl Into<String>,
        detail: crate::query::QueryFieldErrorDetail<'_>,
    ) -> Self {
        Self::QueryInvalidField {
            message: message.into(),
            details: detail.to_json(),
        }
    }

    /// Construct [`WyrdError::QueryTooComplex`].
    #[must_use]
    pub fn query_too_complex(
        message: impl Into<String>,
        cap: &'static str,
        actual: usize,
        limit: usize,
    ) -> Self {
        Self::QueryTooComplex {
            message: message.into(),
            details: serde_json::json!({ "cap": cap, "actual": actual, "limit": limit }),
        }
    }

    /// Construct [`WyrdError::ExperimentInvalidInput`] naming the refused
    /// `field` and why it was refused.
    #[must_use]
    pub fn experiment_invalid_input(field: impl Into<String>, reason: impl Into<String>) -> Self {
        let (field, reason) = (field.into(), reason.into());
        Self::ExperimentInvalidInput {
            message: format!("{field}: {reason}"),
            details: serde_json::json!({ "field": field, "reason": reason }),
        }
    }

    /// Construct [`WyrdError::ExperimentRunNotFound`] for `run_id`.
    #[must_use]
    pub fn experiment_run_not_found(run_id: &str) -> Self {
        Self::ExperimentRunNotFound {
            message: "no such Run is visible to this caller".to_owned(),
            details: serde_json::json!({ "run_id": run_id }),
        }
    }

    /// Construct [`WyrdError::RegistryCardNotFound`].
    #[must_use]
    pub fn registry_card_not_found(message: impl Into<String>) -> Self {
        Self::RegistryCardNotFound {
            message: message.into(),
            details: serde_json::json!({}),
        }
    }

    /// Construct [`WyrdError::RegistrySpecDrift`].
    #[must_use]
    pub fn registry_spec_drift(
        card_uid: impl Into<String>,
        stored_hash: impl Into<String>,
        submitted_hash: impl Into<String>,
    ) -> Self {
        let stored = stored_hash.into();
        let submitted = submitted_hash.into();
        let uid = card_uid.into();
        Self::RegistrySpecDrift {
            message: format!(
                "spec hash mismatch for card {uid}: stored {stored}, submitted {submitted}"
            ),
            details: serde_json::json!({
                "stored_hash": stored,
                "submitted_hash": submitted,
            }),
        }
    }

    /// Construct [`WyrdError::SignedWorkloadMismatch`] for a request selector
    /// naming `selected` on a bearer that already pins `signed`.
    #[must_use]
    pub fn signed_workload_mismatch(
        signed: &crate::ids::CardUid,
        selected: &crate::ids::CardUid,
    ) -> Self {
        Self::SignedWorkloadMismatch {
            message: format!(
                "the bearer pins workload root {signed}; the request selected {selected}"
            ),
            details: serde_json::json!({
                "reason": "signed_workload_mismatch",
                "signed_workload_uid": signed,
                "workload_uid": selected,
            }),
        }
    }

    /// Construct [`WyrdError::WorkloadContextRequired`] with its stable
    /// `workload_context_required` reason; `message` names what lacked a root.
    #[must_use]
    pub fn workload_context_required(message: impl Into<String>) -> Self {
        Self::WorkloadContextRequired {
            message: message.into(),
            details: serde_json::json!({ "reason": "workload_context_required" }),
        }
    }

    /// Construct [`WyrdError::AuthorizationUnavailable`] for `reason`.
    #[must_use]
    pub fn authorization_unavailable(reason: &'static str) -> Self {
        Self::AuthorizationUnavailable {
            message: format!("current authorization state is unavailable: {reason}"),
            details: serde_json::json!({ "reason": reason }),
        }
    }

    /// Construct [`WyrdError::RegistryUnavailable`].
    #[must_use]
    pub fn registry_unavailable(message: impl Into<String>) -> Self {
        Self::RegistryUnavailable {
            message: message.into(),
            details: serde_json::json!({}),
        }
    }

    /// Construct [`WyrdError::RegistryListLimitOutOfRange`].
    #[must_use]
    pub fn registry_list_limit_out_of_range(limit: u32, max: u32) -> Self {
        Self::RegistryListLimitOutOfRange {
            message: format!("limit {limit} is out of range 1..={max}"),
            details: serde_json::json!({ "limit": limit, "max": max }),
        }
    }

    /// Construct [`WyrdError::RegistryCardRefUidNotResolvableHere`].
    #[must_use]
    pub fn registry_card_ref_uid_not_resolvable_here(message: impl Into<String>) -> Self {
        Self::RegistryCardRefUidNotResolvableHere {
            message: message.into(),
            details: serde_json::json!({}),
        }
    }

    /// Construct [`WyrdError::RegistryRequirementNotResolvableHere`].
    #[must_use]
    pub fn registry_requirement_not_resolvable_here(message: impl Into<String>) -> Self {
        Self::RegistryRequirementNotResolvableHere {
            message: message.into(),
            details: serde_json::json!({}),
        }
    }

    /// Convert an [`crate::ids::IdError`] to a [`WyrdError`] (registry context).
    #[must_use]
    pub fn from_card_uid_error(e: crate::ids::IdError) -> Self {
        Self::Internal {
            message: format!("card_uid construction failed: {e}"),
            details: serde_json::json!({}),
        }
    }

    /// Convert a [`crate::envelope::SpecCanonicalizationError`] to [`WyrdError`].
    #[must_use]
    pub fn from_spec_canonicalization(e: crate::envelope::SpecCanonicalizationError) -> Self {
        Self::RegistryInvalidCardSpec {
            message: format!("spec canonicalization failed: {e}"),
            details: serde_json::json!({}),
        }
    }

    /// Convert a spec serialization [`serde_json::Error`] to [`WyrdError`].
    #[must_use]
    pub fn from_spec_serialization(e: serde_json::Error) -> Self {
        Self::Internal {
            message: format!("spec serialization failed: {e}"),
            details: serde_json::json!({}),
        }
    }
}

impl From<skald_spec::SkaldError> for WyrdError {
    /// Maps each Prompt-facing Skald error to its public Prompt catalog
    /// variant, carrying the offending name, path, provider, or field as
    /// details; any other Skald error becomes an internal error that keeps its
    /// Skald code.
    fn from(error: skald_spec::SkaldError) -> Self {
        let message = error.to_string();
        match error {
            skald_spec::SkaldError::MissingVariable(name) => Self::PromptMissingVariable {
                message,
                details: serde_json::json!({ "name": name }),
            },
            skald_spec::SkaldError::MediaPlaceholderNotFound { name } => {
                Self::PromptUndeclaredMediaPlaceholder {
                    message,
                    details: serde_json::json!({ "name": name }),
                }
            }
            skald_spec::SkaldError::MediaPlaceholderNotIsolated { name } => {
                Self::PromptMediaPlaceholderNotIsolated {
                    message,
                    details: serde_json::json!({ "name": name }),
                }
            }
            skald_spec::SkaldError::MediaInSystemMessage { name } => {
                Self::PromptMediaInSystemMessage {
                    message,
                    details: serde_json::json!({ "name": name }),
                }
            }
            skald_spec::SkaldError::UnsupportedMediaForProvider { provider, kind } => {
                Self::PromptUnsupportedMediaForProvider {
                    message,
                    details: serde_json::json!({
                        "provider": format!("{provider:?}"),
                        "kind": format!("{kind:?}"),
                    }),
                }
            }
            skald_spec::SkaldError::InvalidMediaType(source) => Self::PromptInvalidMediaType {
                message,
                details: serde_json::json!({ "source": source }),
            },
            skald_spec::SkaldError::MissingMediaVariable { name } => {
                Self::PromptMissingMediaVariable {
                    message,
                    details: serde_json::json!({ "name": name }),
                }
            }
            skald_spec::SkaldError::MediaNotRegularFile { path } => {
                Self::PromptMediaNotRegularFile {
                    message,
                    details: serde_json::json!({ "path": path }),
                }
            }
            skald_spec::SkaldError::MediaTooLarge { path, size, limit } => {
                Self::PromptMediaTooLarge {
                    message,
                    details: serde_json::json!({ "path": path, "size": size, "limit": limit }),
                }
            }
            skald_spec::SkaldError::MediaInvalidExtension { path, kind } => {
                Self::PromptMediaInvalidExtension {
                    message,
                    details: serde_json::json!({ "path": path, "kind": format!("{kind:?}") }),
                }
            }
            skald_spec::SkaldError::MediaIo(source) => Self::PromptMediaIo {
                message,
                details: serde_json::json!({ "source": source }),
            },
            skald_spec::SkaldError::UnsupportedConversion { src, dst } => {
                Self::PromptUnsupportedHandoff {
                    message,
                    details: serde_json::json!({
                        "src": format!("{src:?}"),
                        "dst": format!("{dst:?}"),
                    }),
                }
            }
            skald_spec::SkaldError::SettingsProviderMismatch { expected, got } => {
                Self::PromptSettingsProviderMismatch {
                    message,
                    details: serde_json::json!({
                        "expected": format!("{expected:?}"),
                        "got": format!("{got:?}"),
                    }),
                }
            }
            skald_spec::SkaldError::SettingsDecode {
                provider,
                message: source,
            } => Self::PromptSettingsDecode {
                message,
                details: serde_json::json!({
                    "provider": format!("{provider:?}"),
                    "source": source,
                }),
            },
            skald_spec::SkaldError::PromptInvalid {
                field,
                message: source,
            } => Self::PromptInvalid {
                message,
                details: serde_json::json!({ "field": field, "source": source }),
            },
            other => Self::internal_from_skald(other.code(), other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::WyrdError;

    /// Every stable code a public Python owner emits today, in the order the
    /// owning crate lists it. Each entry pairs the catalog code with the HTTP
    /// status its owner already reports, so a silent status change is a test
    /// failure rather than a wire-visible regression.
    const PYTHON_BOUNDARY_CODES: &[(&str, u16)] = &[
        ("WYRD_AGENT_404_TOOL", 404),
        ("WYRD_AGENT_404_TOOL_NOT_IN_AGENT", 404),
        ("WYRD_AGENT_409_PROVIDER_MISMATCH", 409),
        ("WYRD_AGENT_412_DELEGATION_DEPTH", 412),
        ("WYRD_AGENT_422_INVALID_ARGUMENT", 422),
        ("WYRD_AGENT_422_LOOP_MESSAGE_TYPE", 422),
        ("WYRD_AGENT_422_PROMPT", 422),
        ("WYRD_AGENT_422_STRUCTURED_INVALID", 422),
        ("WYRD_AGENT_422_TOOL_ARGS", 422),
        ("WYRD_AGENT_500_CALLBACK_PANIC", 500),
        ("WYRD_AGENT_500_JOURNAL", 500),
        ("WYRD_AGENT_500_MAX_ITERATIONS", 500),
        ("WYRD_AGENT_502_PROVIDER", 502),
        ("WYRD_AGENT_504_TIMEOUT", 504),
        ("WYRD_SESSION_500_APPEND", 500),
        ("WYRD_SESSION_500_RECENT", 500),
        ("WYRD_TOOL_400_INVALID_SCHEMA", 400),
        ("WYRD_TOOL_404_NOT_REGISTERED", 404),
        ("WYRD_TOOL_409_NAME_TAKEN", 409),
        ("WYRD_TOOL_422_INPUT", 422),
        ("WYRD_TOOL_500_CALL", 500),
        ("WYRD_TOOL_500_OUTPUT", 500),
        ("WYRD_RUNTIME_404_PROVIDER", 404),
        ("WYRD_RUNTIME_422_RESPONSE_DECODE", 422),
        ("WYRD_CLIENT_400_CONFIG_INVALID", 400),
        ("WYRD_CLIENT_401_NO_CREDENTIALS", 401),
        ("WYRD_CLIENT_401_SAVED_LOGIN_UNUSABLE", 401),
        ("WYRD_CLIENT_413_PAYLOAD_TOO_LARGE", 413),
        ("WYRD_CLIENT_422_ROW_DESERIALIZATION", 422),
        ("WYRD_CLIENT_429_QUEUE_FULL", 429),
        ("WYRD_CLIENT_503_TRANSPORT_DOWN", 503),
        ("WYRD_CLIENT_504_FLUSH_TIMEOUT", 504),
    ];

    /// Proves every code a public Python owner emits is owned by the catalog.
    ///
    /// `from_code` is the reconstruction the client, queue, and Python
    /// boundaries all route through. A code with no catalog variant returns
    /// `None` there and its caller degrades the failure to an opaque internal
    /// error, which is exactly the loss of actionable metadata this change
    /// exists to prevent.
    ///
    /// # Panics
    ///
    /// Panics when a listed code has no catalog variant, reconstructs onto a
    /// different code, reports a status that disagrees with its own code
    /// segment, or carries placeholder title or remediation text.
    #[test]
    fn python_boundary_codes_resolve_through_the_catalog() {
        for (code, status) in PYTHON_BOUNDARY_CODES {
            let error = WyrdError::from_code(
                code,
                "boundary failure".to_owned(),
                serde_json::json!({ "field": "value" }),
            )
            .unwrap_or_else(|| panic!("{code} has no derive-backed catalog variant"));

            assert_eq!(error.code(), *code, "reconstruction changed the code");
            assert_eq!(error.status(), *status, "{code} status regressed");
            assert!(!error.title().is_empty(), "{code} has no title");
            assert!(
                error.remediation().len() > 20,
                "{code} remediation is not actionable: {}",
                error.remediation()
            );

            let problem = error.as_problem_json();
            assert_eq!(problem["code"], *code);
            assert_eq!(problem["status"], *status);
            assert_eq!(problem["detail"], "boundary failure");
            assert_eq!(problem["details"]["field"], "value");
        }
    }

    /// The Bifrost serialization code the queue emits is catalog-owned too.
    ///
    /// `BifrostError` variants are not `{ message, details }` shaped, so they
    /// never reconstruct through `from_code`; the guard here is that the code
    /// exists with its real 400 status instead of being absent entirely.
    ///
    /// # Panics
    ///
    /// Panics when the schema-parse code or status drifts.
    #[test]
    fn bifrost_schema_parse_is_catalog_owned() {
        let error = WyrdError::Vala {
            error: crate::vala::error::BifrostError::SchemaParse {
                detail: "column 'age' is not an i64".to_owned(),
            },
        };

        assert_eq!(error.code(), "WYRD_VALA_400_SCHEMA_PARSE");
        assert_eq!(error.status(), 400);
        assert_eq!(
            error.as_problem_json()["details"]["data"]["detail"],
            "column 'age' is not an i64"
        );
    }

    #[test]
    fn auth_codes_match_status() {
        for error in auth_errors() {
            let status = error
                .code()
                .split('_')
                .nth(2)
                .expect("error code has status segment")
                .parse::<u16>()
                .expect("status segment is numeric");

            assert_eq!(status, error.status());
        }
    }

    #[test]
    fn auth_variant_problem_json_roundtrips() {
        let error = WyrdError::Unauthenticated {
            message: "missing bearer token".to_owned(),
            details: serde_json::json!({ "header": "x-wyrd-access-token" }),
        };
        let problem = error.as_problem_json();

        assert_eq!(problem["code"], "WYRD_AUTH_401_UNAUTHENTICATED");
        assert_eq!(problem["status"], 401);
        assert_eq!(problem["title"], "Not authenticated");
        assert_eq!(
            problem["remediation"],
            "Present a valid Wyrd token as `X-Wyrd-Access-Token: Bearer <token>`."
        );
        assert_eq!(problem["detail"], "missing bearer token");
        assert_eq!(problem["details"]["header"], "x-wyrd-access-token");
        assert!(
            problem["type"]
                .as_str()
                .expect("problem type is a string")
                .ends_with("WYRD_AUTH_401_UNAUTHENTICATED")
        );
    }

    #[test]
    fn auth_variants_serde_tag() {
        let error = WyrdError::PermissionDeniedRbac {
            message: "card write is required".to_owned(),
            details: serde_json::json!({ "required": { "resource": "cards", "action": "write" } }),
        };
        let value = serde_json::to_value(error).expect("auth error serializes");

        assert_eq!(value["kind"], "permission_denied_rbac");
    }

    #[test]
    fn permission_rbac_problem_json_carries_required() {
        let error = WyrdError::PermissionDeniedRbac {
            message: "principal lacks cards/write".to_owned(),
            details: serde_json::json!({
                "required": { "resource": "cards", "action": "write" },
                "principal": "018f5f1f-0000-7000-8000-000000000001",
            }),
        };
        let problem = error.as_problem_json();

        assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
        assert_eq!(problem["status"], 403);
        assert_eq!(problem["title"], "Permission denied (RBAC)");
        assert_eq!(problem["details"]["required"]["resource"], "cards");
        assert_eq!(problem["details"]["required"]["action"], "write");
    }

    /// An invalid API key's problem document carries its stable 401 code and a
    /// remediation that points the caller at `wyrd principal credential issue`.
    ///
    /// # Panics
    ///
    /// Panics when the code differs or the remediation is missing, not a
    /// string, or does not name the credential-issue command.
    #[test]
    fn api_key_invalid_remediation_names_credential_issue() {
        let error = WyrdError::ApiKeyInvalid {
            message: "api key rejected".to_owned(),
            details: serde_json::json!({}),
        };
        let problem = error.as_problem_json();

        assert_eq!(problem["code"], "WYRD_AUTH_401_API_KEY_INVALID");
        assert!(
            problem["remediation"]
                .as_str()
                .expect("remediation is string")
                .contains("wyrd principal credential issue")
        );
    }

    #[test]
    fn invalid_card_ref_version_is_distinct_from_verifier_code() {
        let issuer_error = WyrdError::InvalidCardRefVersion {
            message: "card_ref.version was a requirement".to_owned(),
            details: serde_json::json!({ "got": "^1" }),
        };
        let verifier_error = WyrdError::InvalidCardRef {
            message: "card_ref claim missing".to_owned(),
            details: serde_json::json!({}),
        };

        assert_eq!(
            issuer_error.code(),
            "WYRD_AUTH_400_INVALID_CARD_REF_VERSION"
        );
        assert_eq!(issuer_error.status(), 400);
        assert_eq!(verifier_error.code(), "WYRD_AUTH_401_INVALID_CARD_REF");
        assert_eq!(verifier_error.status(), 401);
    }

    #[test]
    fn token_expired_problem_json() {
        let error = WyrdError::TokenExpired {
            message: "token expired".to_owned(),
            details: serde_json::json!({}),
        };
        let problem = error.as_problem_json();

        assert_eq!(problem["code"], "WYRD_AUTH_401_TOKEN_EXPIRED");
        assert_eq!(problem["status"], 401);
        assert_eq!(problem["title"], "Token expired");
        assert!(
            problem["type"]
                .as_str()
                .expect("problem type is a string")
                .ends_with("WYRD_AUTH_401_TOKEN_EXPIRED")
        );
    }

    #[test]
    fn token_expired_serde_tag() {
        let error = WyrdError::TokenExpired {
            message: "token expired".to_owned(),
            details: serde_json::json!({}),
        };
        let value = serde_json::to_value(error).expect("auth error serializes");

        assert_eq!(value["kind"], "token_expired");
    }

    #[test]
    fn invalid_token_problem_json() {
        let error = WyrdError::InvalidToken {
            message: "signature mismatch".to_owned(),
            details: serde_json::json!({}),
        };
        let problem = error.as_problem_json();

        assert_eq!(problem["code"], "WYRD_AUTH_401_INVALID_TOKEN");
        assert_eq!(problem["status"], 401);
        assert_eq!(problem["title"], "Invalid token");
        assert!(
            problem["type"]
                .as_str()
                .expect("problem type is a string")
                .ends_with("WYRD_AUTH_401_INVALID_TOKEN")
        );
    }

    #[test]
    fn invalid_token_serde_tag() {
        let error = WyrdError::InvalidToken {
            message: "signature mismatch".to_owned(),
            details: serde_json::json!({}),
        };
        let value = serde_json::to_value(error).expect("auth error serializes");

        assert_eq!(value["kind"], "invalid_token");
    }

    #[test]
    fn credential_revoked_problem_json() {
        let error = WyrdError::CredentialRevoked {
            message: "api key wyrd_sk_abc revoked".to_owned(),
            details: serde_json::json!({ "prefix": "wyrd_sk_abc" }),
        };
        let problem = error.as_problem_json();

        assert_eq!(problem["code"], "WYRD_AUTH_401_CREDENTIAL_REVOKED");
        assert_eq!(problem["status"], 401);
        assert_eq!(problem["title"], "Credential revoked");
        assert!(
            problem["type"]
                .as_str()
                .expect("problem type is a string")
                .ends_with("WYRD_AUTH_401_CREDENTIAL_REVOKED")
        );
    }

    #[test]
    fn credential_revoked_serde_tag() {
        let error = WyrdError::CredentialRevoked {
            message: "credential revoked".to_owned(),
            details: serde_json::json!({}),
        };
        let value = serde_json::to_value(error).expect("auth error serializes");

        assert_eq!(value["kind"], "credential_revoked");
    }

    /// One instance of every authentication and credential error, used to check
    /// that each code's status segment matches its HTTP status.
    fn auth_errors() -> Vec<WyrdError> {
        vec![
            WyrdError::Unauthenticated {
                message: "missing bearer token".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::TokenExpired {
                message: "token expired".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::InvalidToken {
                message: "token rejected".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::BadTokenFormat {
                message: "X-Wyrd-Access-Token is not a compact Wyrd JWT".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::UnsupportedGrantType {
                message: "unsupported grant_type".to_owned(),
                details: serde_json::json!({ "supported_grant_types": ["wyrd_api_key"] }),
            },
            WyrdError::InvalidState {
                message: "state was missing or replayed".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::DeviceAuthorization {
                message: "the person has not approved this device code yet".to_owned(),
                details: serde_json::json!({ "error": "authorization_pending" }),
            },
            WyrdError::OriginRefused {
                message: "browser request origin refused".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::MethodUnavailable {
                message: "password sign-in is not available for this workspace".to_owned(),
                details: serde_json::json!({ "reason": "method_unavailable" }),
            },
            WyrdError::PasswordInvalid {
                message: "username or password not accepted".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::PasswordAttempts {
                message: "too many password attempts".to_owned(),
                details: serde_json::json!({ "retry_after_seconds": 900 }),
            },
            WyrdError::SignupAttempts {
                message: "too many workspace signups".to_owned(),
                details: serde_json::json!({ "retry_after_seconds": 3600 }),
            },
            WyrdError::SignInAttempts {
                message: "too many sign-in starts".to_owned(),
                details: serde_json::json!({ "retry_after_seconds": 3600 }),
            },
            WyrdError::EmailAttempts {
                message: "too many email requests".to_owned(),
                details: serde_json::json!({ "retry_after_seconds": 3600 }),
            },
            WyrdError::SignupWorkspaceLimit {
                message: "workspace limit reached".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::SignupChallenge {
                message: "signup challenge not passed".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::OneTimeCodeInvalid {
                message: "one-time code not accepted".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RecentLoginRequired {
                message: "recent sign-in required".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::InvalidNonce {
                message: "id token nonce mismatch".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RefreshReused {
                message: "rotated refresh token reused".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RefreshRevoked {
                message: "refresh token revoked".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::DelegationDepthExceededIssue {
                message: "delegation chain would exceed depth 5".to_owned(),
                details: serde_json::json!({ "max": 5 }),
            },
            WyrdError::UnrepresentableDelegation {
                message: "delegated permissions cannot be represented".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::PrincipalKindCardKindMismatch {
                message: "model cards cannot back service accounts".to_owned(),
                details: serde_json::json!({ "card_kind": "model" }),
            },
            WyrdError::InvalidCardRefVersion {
                message: "card_ref.version must be pinned".to_owned(),
                details: serde_json::json!({ "got": "^1" }),
            },
            WyrdError::ApiKeyInvalid {
                message: "api key rejected".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::InvalidCardRef {
                message: "card_ref missing".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::DelegationDepthExceededVerify {
                message: "delegation chain exceeds depth 5".to_owned(),
                details: serde_json::json!({ "depth": 6, "max": 5 }),
            },
            WyrdError::PrincipalNotFound {
                message: "requested subject not found".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::AuthVerifyUnavailable {
                message: "permission resolver unavailable".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::AuthorizationUnavailable {
                message: "authorization state unavailable".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::PlatformTelemetryUnavailable {
                message: "metrics backend unavailable".to_owned(),
                details: serde_json::json!({ "source": "metrics" }),
            },
            WyrdError::DiscoveryUnavailable {
                message: "oidc discovery unavailable".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::PermissionUnauthenticated {
                message: "permission check requires authentication".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::PermissionDeniedRbac {
                message: "permission missing".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RoleCorrupt {
                message: "role permissions failed to decode".to_owned(),
                details: serde_json::json!({ "role": "bad_role" }),
            },
            WyrdError::BuiltinRoleImmutableName {
                message: "builtin role name cannot change".to_owned(),
                details: serde_json::json!({ "constraint": "auth_builtin_role_immutable_name" }),
            },
            WyrdError::CredentialRevoked {
                message: "credential revoked".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::PrincipalOrphaned {
                message: "backing card deleted".to_owned(),
                details: serde_json::json!({}),
            },
        ]
    }
}

#[cfg(test)]
mod wyrd_cfg_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wyrd_cfg_400_invalid_toml_round_trip() {
        let e = WyrdError::CfgInvalidToml {
            message: "expected `=` after key".into(),
            details: json!({ "path": "/tmp/wyrd.toml", "source": "toml" }),
        };
        let json_str = serde_json::to_string(&e).unwrap();
        let back: WyrdError = serde_json::from_str(&json_str).unwrap();
        assert_eq!(back.code(), "WYRD_CFG_400_INVALID_TOML");
        assert_eq!(back.status(), 400);
        assert!(!back.remediation().is_empty());
    }

    #[test]
    fn wyrd_cfg_400_schema_mismatch_round_trip() {
        let e = WyrdError::CfgSchemaMismatch {
            message: "unknown field `defaut`".into(),
            details: json!({
                "path": "/tmp/wyrd.toml",
                "serde_message": "unknown field `defaut`, expected one of …",
            }),
        };
        let json_str = serde_json::to_string(&e).unwrap();
        let back: WyrdError = serde_json::from_str(&json_str).unwrap();
        assert_eq!(back.code(), "WYRD_CFG_400_SCHEMA_MISMATCH");
        assert_eq!(back.status(), 400);
        assert!(!back.remediation().is_empty());
    }

    #[test]
    fn wyrd_cfg_400_name_default_rejected_round_trip() {
        let e = WyrdError::CfgNameDefaultRejected {
            message: "`name` may not be defaulted; remove from table `[defaults]`".into(),
            details: json!({ "table": "[defaults]" }),
        };
        let json_str = serde_json::to_string(&e).unwrap();
        let back: WyrdError = serde_json::from_str(&json_str).unwrap();
        assert_eq!(back.code(), "WYRD_CFG_400_NAME_DEFAULT_REJECTED");
        assert_eq!(back.status(), 400);
        assert!(!back.remediation().is_empty());
    }
}

#[cfg(test)]
mod error_registry_tests {
    use crate::error::WyrdError;

    fn registry_errors() -> Vec<WyrdError> {
        vec![
            WyrdError::RegistryInvalidCardSpec {
                message: "unknown kind".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryInvalidVersionBlock {
                message: "service cards require a pin version".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistrySpecTooLarge {
                message: "spec exceeds 256 KiB".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryVersionRequired {
                message: "metadata.version is required".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryListLimitOutOfRange {
                message: "limit out of range".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryCardRefUidNotResolvableHere {
                message: "uid not resolvable here".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryRequirementNotResolvableHere {
                message: "requirement version not accepted here".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryCardNotFound {
                message: "card not found".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryVersionConflict {
                message: "version conflict".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistrySpecDrift {
                message: "spec changed for immutable version".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryUnavailable {
                message: "registry unavailable".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::PrincipalOrphaned {
                message: "backing card deleted".to_owned(),
                details: serde_json::json!({}),
            },
        ]
    }

    #[test]
    fn every_registry_variant_has_problem_json_round_trip() {
        for err in registry_errors() {
            let problem = err.as_problem_json();
            let code = problem["code"].as_str().expect("code is a string");
            assert!(
                code.starts_with("WYRD_REGISTRY_") || code.starts_with("WYRD_AUTH_"),
                "unexpected code prefix: {code}"
            );
            assert!(problem["status"].as_u64().unwrap() >= 400);
            assert!(problem["title"].as_str().is_some());
        }
    }

    #[test]
    fn typed_problem_matches_problem_json() {
        let error = WyrdError::RegistryUnavailable {
            message: "transient".to_owned(),
            details: serde_json::json!({"retryable": true}),
        };

        assert_eq!(
            serde_json::to_value(error.problem()).expect("problem serializes"),
            error.as_problem_json()
        );
    }

    #[test]
    fn registry_unavailable_status_is_503() {
        let err = WyrdError::RegistryUnavailable {
            message: "transient".to_owned(),
            details: serde_json::json!({}),
        };
        let problem = err.as_problem_json();
        assert_eq!(problem["status"], 503);
        assert_eq!(problem["code"], "WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE");
    }

    #[test]
    fn spec_drift_status_is_409() {
        let err = WyrdError::RegistrySpecDrift {
            message: "drift".to_owned(),
            details: serde_json::json!({}),
        };
        let problem = err.as_problem_json();
        assert_eq!(problem["status"], 409);
        assert_eq!(problem["code"], "WYRD_REGISTRY_409_SPEC_DRIFT");
    }

    #[test]
    fn registry_card_not_found_status_is_404() {
        let err = WyrdError::RegistryCardNotFound {
            message: "not found".to_owned(),
            details: serde_json::json!({}),
        };
        let problem = err.as_problem_json();
        assert_eq!(problem["status"], 404);
        assert_eq!(problem["code"], "WYRD_REGISTRY_404_CARD_NOT_FOUND");
    }

    #[test]
    fn registry_400_variants_all_return_status_400() {
        let cases = vec![
            WyrdError::RegistryInvalidCardSpec {
                message: "bad spec".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryInvalidVersionBlock {
                message: "bad version".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistrySpecTooLarge {
                message: "too large".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryVersionRequired {
                message: "version required".to_owned(),
                details: serde_json::json!({}),
            },
            WyrdError::RegistryListLimitOutOfRange {
                message: "limit out of range".to_owned(),
                details: serde_json::json!({}),
            },
        ];
        for err in cases {
            let problem = err.as_problem_json();
            assert_eq!(
                problem["status"], 400,
                "expected status 400 for {}",
                problem["code"]
            );
        }
    }

    #[test]
    fn registry_version_conflict_status_is_500() {
        let err = WyrdError::RegistryVersionConflict {
            message: "uid mismatch".to_owned(),
            details: serde_json::json!({}),
        };
        let problem = err.as_problem_json();
        assert_eq!(problem["status"], 500);
        assert_eq!(problem["code"], "WYRD_REGISTRY_500_VERSION_CONFLICT");
    }

    #[test]
    fn principal_orphaned_status_matches_embedded_code() {
        let err = WyrdError::PrincipalOrphaned {
            message: "card deleted".to_owned(),
            details: serde_json::json!({}),
        };
        let problem = err.as_problem_json();
        let code = problem["code"].as_str().expect("code is a string");
        let status = problem["status"].as_u64().expect("status is a number");
        let code_status: u64 = code
            .split('_')
            .find(|s| s.chars().all(|c| c.is_ascii_digit()))
            .and_then(|s| s.parse().ok())
            .expect("code must embed a numeric status");
        assert_eq!(code_status, status);
    }
}

#[cfg(test)]
mod error_storage_tests {
    use std::collections::HashSet;

    use crate::error::WyrdError;
    use crate::error::storage::WyrdStorageError;

    #[test]
    fn storage_error_codes_statuses_and_titles_are_stable() {
        let cases = storage_errors()
            .into_iter()
            .map(|error| (error.code(), error.status(), error.title()))
            .collect::<Vec<_>>();

        assert_eq!(
            cases,
            vec![
                (
                    "WYRD_STORAGE_400_TENANT_PATH_MISMATCH",
                    400,
                    "Tenant path validation rejected upload init",
                ),
                (
                    "WYRD_STORAGE_400_ARTIFACT_TOO_LARGE",
                    400,
                    "Artifact size exceeds backend capacity",
                ),
                (
                    "WYRD_STORAGE_400_SHA256_INVALID",
                    400,
                    "Invalid SHA-256 in upload init",
                ),
                (
                    "WYRD_STORAGE_400_SIZE_INVALID",
                    400,
                    "Invalid expected_size_bytes",
                ),
                (
                    "WYRD_STORAGE_400_SHA256_MISMATCH",
                    400,
                    "Stored object SHA-256 does not match expected_sha256",
                ),
                (
                    "WYRD_STORAGE_400_SIZE_MISMATCH",
                    400,
                    "Stored object byte length does not match expected_size_bytes",
                ),
                (
                    "WYRD_STORAGE_400_INVALID_UPLOAD_ID",
                    400,
                    "Upload id not recognised",
                ),
                (
                    "WYRD_STORAGE_400_INVALID_URI",
                    400,
                    "Source URI failed to parse",
                ),
                (
                    "WYRD_STORAGE_400_TENANT_PREFIX_INVALID",
                    400,
                    "Source URI tenant prefix is not a UUIDv7",
                ),
                (
                    "WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT",
                    403,
                    "Upload belongs to a different tenant",
                ),
                (
                    "WYRD_STORAGE_404_OBJECT_NOT_FOUND",
                    404,
                    "Object not found in backend",
                ),
                (
                    "WYRD_STORAGE_404_UPLOAD_NOT_FOUND",
                    404,
                    "Upload id not found",
                ),
                (
                    "WYRD_STORAGE_409_UPLOAD_NOT_PENDING",
                    409,
                    "Cannot complete or abort a terminal upload",
                ),
                (
                    "WYRD_STORAGE_409_UPLOAD_CARD_OWNED",
                    409,
                    "Card files are deleted with their Card",
                ),
                (
                    "WYRD_STORAGE_409_ENCRYPTION_MISSING",
                    409,
                    "Server-side encryption verification failed",
                ),
                (
                    "WYRD_STORAGE_412_PRECONDITION",
                    412,
                    "Object changed during download",
                ),
                (
                    "WYRD_STORAGE_416_RANGE_NOT_SATISFIABLE",
                    416,
                    "Source changed mid-download",
                ),
                (
                    "WYRD_STORAGE_500_BACKEND",
                    500,
                    "Backend storage operation failed",
                ),
                (
                    "WYRD_STORAGE_500_CONFIG_INVALID",
                    500,
                    "Storage settings invalid",
                ),
                (
                    "WYRD_STORAGE_500_CREDENTIAL_CHAIN",
                    500,
                    "Backend credential chain failed",
                ),
                (
                    "WYRD_STORAGE_500_LIFECYCLE_MISSING",
                    500,
                    "S3 lifecycle missing required rule",
                ),
                (
                    "WYRD_STORAGE_503_PRESIGN_EXPIRED",
                    503,
                    "Presigned URL expired",
                ),
                (
                    "WYRD_STORAGE_503_BACKEND_UNAVAILABLE",
                    503,
                    "Backend transiently unavailable",
                ),
            ]
        );

        let unique = cases
            .iter()
            .map(|(code, _, _)| *code)
            .collect::<HashSet<_>>();
        assert_eq!(unique.len(), cases.len(), "duplicate storage error code");
    }

    #[test]
    fn storage_error_lifts_into_problem_json_without_losing_code() {
        let error: WyrdError = WyrdStorageError::ObjectNotFound {
            storage_path: "tenant/cards/card/model.bin".to_owned(),
        }
        .into();

        let problem = error.as_problem_json();

        assert_eq!(error.code(), "WYRD_STORAGE_404_OBJECT_NOT_FOUND");
        assert_eq!(error.status(), 404);
        assert_eq!(problem["code"], "WYRD_STORAGE_404_OBJECT_NOT_FOUND");
        assert_eq!(problem["status"], 404);
        assert_eq!(problem["title"], "Object not found in backend");
        assert_eq!(
            problem["detail"],
            "object not found at tenant/cards/card/model.bin"
        );
        assert_eq!(
            problem["details"]["variant"], "object_not_found",
            "storage details retain the storage enum discriminant"
        );
    }

    fn storage_errors() -> Vec<WyrdStorageError> {
        vec![
            WyrdStorageError::TenantPathMismatch { detail: "x".into() },
            WyrdStorageError::ArtifactTooLarge {
                actual: 2,
                limit: 1,
            },
            WyrdStorageError::Sha256Invalid { detail: "x".into() },
            WyrdStorageError::SizeInvalid(0),
            WyrdStorageError::Sha256Mismatch {
                expected: "a".into(),
                actual: "b".into(),
            },
            WyrdStorageError::SizeMismatch {
                expected: 1,
                actual: 2,
            },
            WyrdStorageError::InvalidUploadId { reason: "x".into() },
            WyrdStorageError::InvalidUri { detail: "x".into() },
            WyrdStorageError::TenantPrefixInvalid { detail: "x".into() },
            WyrdStorageError::TenantPathForeign,
            WyrdStorageError::ObjectNotFound {
                storage_path: "x".into(),
            },
            WyrdStorageError::UploadNotFound,
            WyrdStorageError::UploadNotPending,
            WyrdStorageError::UploadCardOwned,
            WyrdStorageError::EncryptionMissing,
            WyrdStorageError::PreconditionFailed,
            WyrdStorageError::RangeNotSatisfiable,
            WyrdStorageError::Backend { detail: "x".into() },
            WyrdStorageError::ConfigInvalid { detail: "x".into() },
            WyrdStorageError::CredentialChain {
                backend: "s3".into(),
            },
            WyrdStorageError::LifecycleMissing,
            WyrdStorageError::PresignExpired { detail: "x".into() },
            WyrdStorageError::BackendUnavailable { status: 503 },
        ]
    }
}

#[cfg(test)]
mod error_vala_tests {
    use crate::error::WyrdError;
    use crate::vala::error::BifrostError;

    #[test]
    fn bifrost_error_delegates_code_and_status_into_wyrd_error() {
        let cases = vec![
            (
                BifrostError::FingerprintMismatch {
                    table: "tenant.events".to_owned(),
                },
                "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH",
                409u16,
            ),
            (
                BifrostError::TableVersionConflict {
                    table: "tenant.events".to_owned(),
                    table_version: crate::vala::ids::TableVersion::INITIAL,
                },
                "WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT",
                409,
            ),
            (
                BifrostError::QueryInvalidSql {
                    detail: "not a SELECT".to_owned(),
                },
                "WYRD_VALA_400_QUERY_INVALID_SQL",
                400,
            ),
            (
                BifrostError::QueryResultTooLarge,
                "WYRD_VALA_413_QUERY_RESULT_TOO_LARGE",
                413,
            ),
            (
                BifrostError::QueryMemoryRequestTooLarge,
                "WYRD_VALA_422_QUERY_MEMORY_REQUEST_TOO_LARGE",
                422,
            ),
            (
                BifrostError::QueryTimeout,
                "WYRD_VALA_504_QUERY_TIMEOUT",
                504,
            ),
        ];

        for (wire, code, status) in cases {
            let wire_code = wire.code();
            let wire_status = wire.status();
            let wire_title = wire.title();

            let error: WyrdError = wire.into();

            assert_eq!(error.code(), code);
            assert_eq!(error.status(), status);
            assert_eq!(error.code(), wire_code, "delegate forwards wire code");
            assert_eq!(error.status(), wire_status, "delegate forwards wire status");
            assert_eq!(error.title(), wire_title, "delegate forwards wire title");
        }
    }

    #[test]
    fn bifrost_error_lifts_into_problem_json_without_losing_code() {
        let error: WyrdError = BifrostError::FingerprintMismatch {
            table: "tenant.events".to_owned(),
        }
        .into();

        let problem = error.as_problem_json();

        assert_eq!(
            problem["code"],
            "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH"
        );
        assert_eq!(problem["status"], 409);
        assert_eq!(problem["title"], "Schema fingerprint mismatch");
        assert_eq!(
            problem["details"]["variant"], "fingerprint_mismatch",
            "vala details retain the wire enum discriminant"
        );
    }
}
