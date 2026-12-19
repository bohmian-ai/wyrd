//! Cross-feature HTTP router and middleware.

pub mod error;
pub mod middleware;
pub mod openapi;
pub mod otlp;
pub mod router;
pub mod spa;

pub use router::build_router;

/// The `{tenantKey}` segment that leads every tenant product route's path
/// parameters under `/v1/tenants/{tenantKey}`.
///
/// `require_tenant_route` matches the segment against the caller's verified
/// tenant before any handler runs, so handlers skip it as the first element of
/// their `Path` tuple without allocating.
pub(crate) type TenantKey = serde::de::IgnoredAny;

/// The raw tenant key and resource `path` names under the tenant product
/// mount: `("acme", "cards/inventory")` for `/v1/tenants/acme/cards/inventory`,
/// and `None` for any path outside it.
///
/// The key is the undecoded path segment, so a percent-encoded key never
/// equals a tenant's route key and its route check fails closed.
pub(crate) fn tenant_route(path: &str) -> Option<(&str, &str)> {
    path.strip_prefix("/v1/tenants/")?.split_once('/')
}

/// The resource `path` names under the tenant product mount: `cards/inventory`
/// for `/v1/tenants/acme/cards/inventory`, and `None` for any path outside it.
///
/// Edge layers that run before routing classify tenant routes by this
/// resource, whatever tenant key the path carries; the key itself is checked
/// only after authentication.
pub(crate) fn tenant_resource(path: &str) -> Option<&str> {
    tenant_route(path).map(|(_, resource)| resource)
}

/// The bound of one redacted directory read that may be paged: every row when
/// the caller names no `limit`, else at most `limit` rows plus the one that
/// says whether another page exists.
///
/// Machine callers list complete directories; the UI always sends a limit so
/// each of its reads is bounded.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DirectoryLimit(Option<u32>);

impl DirectoryLimit {
    /// Largest page a directory read accepts.
    const MAX: u32 = 200;

    /// Accept `limit` when absent or between 1 and 200.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` for a page size outside 1–200.
    pub(crate) fn new(limit: Option<u32>) -> Result<Self, wyrd_spec::error::WyrdError> {
        match limit {
            Some(size) if !(1..=Self::MAX).contains(&size) => {
                Err(wyrd_spec::error::WyrdError::Validation {
                    message: "limit must be between 1 and 200".to_owned(),
                    details: serde_json::json!({ "limit": size }),
                })
            }
            _ => Ok(Self(limit)),
        }
    }

    /// The SQL `LIMIT` to bind: one row past the page, or `None` for every row.
    #[must_use]
    pub(crate) fn fetch(self) -> Option<i64> {
        self.0.map(|size| i64::from(size) + 1)
    }

    /// Cut `rows` read with [`Self::fetch`] to the page and return the
    /// continuation `key` derives from its last row, when another page exists.
    pub(crate) fn page<T, K>(self, rows: &mut Vec<T>, key: impl FnOnce(&T) -> K) -> Option<K> {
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
    use super::DirectoryLimit;

    /// An absent limit reads every row with no continuation; a limit reads one
    /// row past the page and continues from the page's last row only when
    /// that extra row arrived; sizes outside 1–200 are refused.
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
}
