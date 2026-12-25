//! Shared HTTP extractors, RFC 9457 error responses, and edge middleware for
//! Wyrd server routes.

pub mod error;
pub mod extract;
pub mod mcp_schema;
pub mod middleware;

use axum::response::{IntoResponse, Response};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{IdempotencyKey, TenantSlug};
use wyrd_spec::storage::IDEMPOTENCY_KEY_HEADER;

/// Wrap `status` and `body` in a response that instructs caches never to store it.
pub fn no_store(status: StatusCode, body: impl IntoResponse) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (header::PRAGMA, HeaderValue::from_static("no-cache")),
        ],
        body,
    )
        .into_response()
}

pub use error::{
    WyrdErrorResponse, auth_error_to_wyrd, body_rejection, internal_failure,
    map_tower_error_to_wyrd, path_rejection, permission_deny_reason_to_wyrd, query_rejection,
    role_admin_error_to_wyrd, seed_error_to_wyrd, sqlx_error_to_wyrd, wyrd_error_response,
    wyrd_error_response_from_parts, wyrd_panic_response,
};
pub use extract::{
    HttpCaller, HttpPlatformCaller, HttpPrincipal, PublicOrigin, RequestSource, request_id,
};

/// The `{tenantKey}` segment that leads every tenant product route's path
/// parameters under `/v1/tenants/{tenantKey}`.
///
/// `require_tenant_route` matches the segment against the caller's verified
/// tenant before any handler runs, so handlers skip it as the first element of
/// their `Path` tuple without allocating.
pub type TenantKey = serde::de::IgnoredAny;

/// The raw tenant key and resource `path` names under the tenant product
/// mount: `("acme", "cards/inventory")` for `/v1/tenants/acme/cards/inventory`,
/// and `None` for any path outside it.
///
/// The key is the undecoded path segment, so a percent-encoded key never
/// equals a tenant's route key and its route check fails closed.
#[must_use]
pub fn tenant_route(path: &str) -> Option<(&str, &str)> {
    path.strip_prefix("/v1/tenants/")?.split_once('/')
}

/// The resource `path` names under the tenant product mount: `cards/inventory`
/// for `/v1/tenants/acme/cards/inventory`, and `None` for any path outside it.
///
/// Edge layers that run before routing classify tenant routes by this
/// resource, whatever tenant key the path carries; the key itself is checked
/// only after authentication.
#[must_use]
pub fn tenant_resource(path: &str) -> Option<&str> {
    tenant_route(path).map(|(_, resource)| resource)
}

/// Extract the tenant slug from the leftmost host label (e.g. `acme` in
/// `acme.wyrd.cloud`). Returns `None` for `localhost`-style hosts.
#[must_use]
pub fn tenant_slug_from_host(headers: &HeaderMap) -> Option<TenantSlug> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let host = host.split(':').next().unwrap_or(host);
    let mut segments = host.split('.').filter(|segment| !segment.is_empty());
    let first = segments.next()?;
    let second = segments.next()?;
    if first == "localhost" || second == "localhost" {
        return None;
    }
    TenantSlug::new(first.to_owned()).ok()
}

/// Build an invalid-token HTTP error response.
#[must_use]
pub fn invalid_token(message: &str) -> WyrdErrorResponse {
    WyrdErrorResponse::from(wyrd_server_auth::errors::invalid_token(message))
}

/// Build an internal HTTP error response when auth signing or verification is unconfigured.
#[must_use]
pub fn auth_not_configured() -> WyrdErrorResponse {
    WyrdErrorResponse::from(wyrd_server_auth::errors::auth_not_configured())
}

/// Extract and validate the required `Idempotency-Key` header for mutating
/// declaration and registration endpoints.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_IDEMPOTENCY_KEY_REQUIRED`-family errors for a
/// missing, non-UTF-8, or invalid key.
pub fn extract_required_idempotency_key(
    headers: &HeaderMap,
) -> Result<IdempotencyKey, WyrdErrorResponse> {
    let value = headers
        .get(header::HeaderName::from_static(IDEMPOTENCY_KEY_HEADER))
        .ok_or_else(|| WyrdError::RegistryIdempotencyKeyRequired {
            message: "Idempotency-Key header is required for this request".to_owned(),
            details: serde_json::json!({ "header": IDEMPOTENCY_KEY_HEADER }),
        })?;
    let value = value
        .to_str()
        .map_err(|_| WyrdError::RegistryIdempotencyKeyInvalid {
            message: "idempotency key header is not valid UTF-8".to_owned(),
            details: serde_json::json!({ "header": IDEMPOTENCY_KEY_HEADER }),
        })?;
    IdempotencyKey::new(value)
        .map_err(|error| WyrdError::RegistryIdempotencyKeyInvalid {
            message: "idempotency key is invalid".to_owned(),
            details: serde_json::json!({
                "header": IDEMPOTENCY_KEY_HEADER,
                "reason": error.to_string(),
            }),
        })
        .map_err(WyrdErrorResponse::from)
}

/// The trimmed search text of a directory read; `None` when absent or blank.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` for text over 128 characters.
pub fn directory_search(q: Option<&str>) -> Result<Option<&str>, WyrdError> {
    const MAX_CHARS: usize = 128;
    let q = q.map(str::trim).filter(|q| !q.is_empty());
    if q.is_some_and(|q| q.chars().count() > MAX_CHARS) {
        return Err(WyrdError::Validation {
            message: format!("q must be at most {MAX_CHARS} characters"),
            details: serde_json::json!({ "field": "q" }),
        });
    }
    Ok(q)
}

/// The bound of one redacted directory read that may be paged: every row when
/// the caller names no `limit`, else at most `limit` rows plus the one that
/// says whether another page exists.
///
/// Machine callers list complete directories; the UI always sends a limit so
/// each of its reads is bounded.
#[derive(Debug, Clone, Copy)]
pub struct DirectoryLimit(Option<u32>);

impl DirectoryLimit {
    /// Largest page a directory read accepts.
    const MAX: u32 = 200;

    /// Accept `limit` when absent or between 1 and 200.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` for a page size outside 1–200.
    pub fn new(limit: Option<u32>) -> Result<Self, WyrdError> {
        match limit {
            Some(size) if !(1..=Self::MAX).contains(&size) => Err(WyrdError::Validation {
                message: "limit must be between 1 and 200".to_owned(),
                details: serde_json::json!({ "limit": size }),
            }),
            _ => Ok(Self(limit)),
        }
    }

    /// The SQL `LIMIT` to bind: one row past the page, or `None` for every row.
    #[must_use]
    pub fn fetch(self) -> Option<i64> {
        self.0.map(|size| i64::from(size) + 1)
    }

    /// Cut `rows` read with [`Self::fetch`] to the page and return the
    /// continuation `key` derives from its last row, when another page exists.
    pub fn page<T, K>(self, rows: &mut Vec<T>, key: impl FnOnce(&T) -> K) -> Option<K> {
        let size = usize::try_from(self.0?).ok()?;
        if rows.len() <= size {
            return None;
        }
        rows.truncate(size);
        rows.last().map(key)
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderMap;

    use super::{DirectoryLimit, extract_required_idempotency_key};

    #[test]
    fn a_directory_limit_pages_only_when_named() {
        let every = DirectoryLimit::new(None).expect("absent limit accepted");
        assert_eq!(every.fetch(), None);
        let mut rows = vec![1, 2, 3];
        assert_eq!(every.page(&mut rows, |row| *row), None);
        assert_eq!(rows, [1, 2, 3]);

        let two = DirectoryLimit::new(Some(2)).expect("limit accepted");
        assert_eq!(two.fetch(), Some(3));
        let mut rows = vec![1, 2, 3];
        assert_eq!(two.page(&mut rows, |row| *row), Some(2));
        assert_eq!(rows, [1, 2]);
        let mut last = vec![1, 2];
        assert_eq!(two.page(&mut last, |row| *row), None);

        for size in [0, 201] {
            assert!(DirectoryLimit::new(Some(size)).is_err());
        }
    }

    #[test]
    fn declaration_requires_idempotency_key() {
        let error = extract_required_idempotency_key(&HeaderMap::new())
            .expect_err("registration must require an idempotency key");

        assert_eq!(error.0.code(), "WYRD_REGISTRY_400_IDEMPOTENCY_KEY_REQUIRED");
        assert_eq!(error.0.status(), 400);
    }

    #[test]
    fn declaration_rejects_malformed_idempotency_key() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Idempotency-Key",
            "".parse().expect("test_setup: header parses"),
        );

        let error = extract_required_idempotency_key(&headers)
            .expect_err("test_setup: empty idempotency key must be rejected");

        assert_eq!(error.0.code(), "WYRD_REGISTRY_400_IDEMPOTENCY_KEY_INVALID");
        assert_eq!(error.0.status(), 400);
    }
}
