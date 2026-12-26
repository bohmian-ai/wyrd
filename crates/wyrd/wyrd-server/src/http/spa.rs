//! Embedded Vite SPA document and static asset serving.
//!
//! Serves the anonymous, revalidated HTML shell (`Cache-Control: no-cache`) on
//! explicitly registered console and entry page routes, and serves compiled,
//! content-hashed assets under `/assets/{*path}` with a one-year immutable
//! cache policy (`Cache-Control: public, max-age=31536000, immutable`).
//!
//! This router never registers a wildcard fallback: missing assets return a
//! plain-text `404 Not Found` (`no-store`), unknown top-level paths remain
//! unmatched, and API/auth/protocol routes retain their own non-HTML owners.
//! SPA routes are intentionally excluded from OpenAPI.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tower::ServiceExt as _;
use wyrd_spec::TenantSlug;

include!(concat!(env!("OUT_DIR"), "/spa_assets.rs"));

/// One embedded static asset tuple: `(url_path, content_type, etag, bytes)`.
pub type EmbeddedAsset = (&'static str, &'static str, &'static str, &'static [u8]);

/// Read-only handle to the embedded Vite SPA document and asset table.
#[derive(Clone, Copy, Debug)]
pub struct SpaAssets {
    /// Whether compiled SPA output was present when this binary was built.
    embedded: bool,
    /// Raw bytes of `dist-spa/index.html`.
    index_html: &'static [u8],
    /// Strong ETag computed for `index_html`.
    index_etag: &'static str,
    /// Embedded asset entries outside `index.html` and `.vite/*`.
    assets: &'static [EmbeddedAsset],
}

impl SpaAssets {
    /// Return the assets embedded at compile time by `build.rs`.
    #[must_use]
    pub const fn embedded() -> Self {
        Self {
            embedded: SPA_EMBEDDED,
            index_html: SPA_INDEX_HTML,
            index_etag: SPA_INDEX_ETAG,
            assets: SPA_ASSETS,
        }
    }

    /// Build an Axum router serving explicit SPA document routes and `/assets/{*path}`.
    ///
    /// Mount this **after** all API, authentication, platform, MCP, OpenAPI,
    /// probe, gateway, and OTLP routers. Only `GET` and `HEAD` are registered.
    pub fn router(self) -> Router {
        Router::new()
            .route("/assets/{*path}", get(serve_asset))
            .route("/", get(serve_root_document))
            .route("/signup", get(serve_root_document))
            .route("/signup/verify", get(serve_root_document))
            .route("/signup/workspace", get(serve_root_document))
            .route("/workspaces", get(serve_root_document))
            .route("/workspaces/verify", get(serve_root_document))
            .route("/platform", get(serve_root_document))
            .route("/platform/ui", get(serve_root_document))
            .route("/platform/ui/{*path}", get(serve_platform_ui_document))
            .route("/t/{tenantKey}", get(serve_tenant_document))
            .route("/t/{tenantKey}/getting-started", get(serve_tenant_document))
            .route("/t/{tenantKey}/login", get(serve_tenant_document))
            .route("/t/{tenantKey}/signup", get(serve_tenant_document))
            .route("/t/{tenantKey}/reset", get(serve_tenant_document))
            .route("/t/{tenantKey}/contact/verify", get(serve_tenant_document))
            .route("/t/{tenantKey}/settings", get(serve_tenant_document))
            .route(
                "/t/{tenantKey}/settings/account",
                get(serve_tenant_document),
            )
            .route("/t/{tenantKey}/settings/people", get(serve_tenant_document))
            .route("/t/{tenantKey}/settings/delete", get(serve_tenant_document))
            .route("/t/{tenantKey}/settings/roles", get(serve_tenant_document))
            .route(
                "/t/{tenantKey}/settings/service-accounts",
                get(serve_tenant_document),
            )
            .route(
                "/t/{tenantKey}/settings/sign-in",
                get(serve_tenant_document),
            )
            .route(
                "/t/{tenantKey}/settings/secrets",
                get(serve_tenant_document),
            )
            .route(
                "/t/{tenantKey}/settings/integrations/notifications",
                get(serve_tenant_document),
            )
            .route(
                "/t/{tenantKey}/settings/expiration",
                get(serve_tenant_document),
            )
            .route(
                "/t/{tenantKey}/settings/gateway",
                get(serve_tenant_document),
            )
            .route("/t/{tenantKey}/settings/usage", get(serve_tenant_document))
            .route("/t/{tenantKey}/verify", get(serve_tenant_document))
            .route(
                "/t/{tenantKey}/verify/executions/{executionId}",
                get(serve_tenant_resource_document),
            )
            .route("/t/{tenantKey}/pulls", get(serve_tenant_document))
            .route(
                "/t/{tenantKey}/pulls/{host}/{repositoryId}/{number}",
                get(serve_pull_request_document),
            )
            .route("/t/{tenantKey}/repositories", get(serve_tenant_document))
            .route(
                "/t/{tenantKey}/repositories/declare/{repositoryId}",
                get(serve_tenant_resource_document),
            )
            .route(
                "/t/{tenantKey}/settings/integrations",
                get(serve_tenant_document),
            )
            .route("/t/{tenantKey}/observe", get(serve_tenant_document))
            .route(
                "/t/{tenantKey}/observe/traces/{traceId}",
                get(serve_tenant_resource_document),
            )
            .route("/t/{tenantKey}/cards", get(serve_tenant_document))
            .route("/t/{tenantKey}/cards/detail", get(serve_tenant_document))
            .route("/t/{tenantKey}/query", get(serve_tenant_document))
            .route("/t/{tenantKey}/dashboards", get(serve_tenant_document))
            .route(
                "/t/{tenantKey}/dashboards/{dashboardId}",
                get(serve_tenant_resource_document),
            )
            .route(
                "/t/{tenantKey}/s/{linkId}",
                get(serve_tenant_resource_document),
            )
            .with_state(self)
    }

    /// Build the HTTP response for an explicit SPA document route.
    ///
    /// Returns `503 Service Unavailable` when built without embedded SPA assets,
    /// `304 Not Modified` when `If-None-Match` matches the shell ETag, or the
    /// anonymous `text/html; charset=utf-8` document with `Cache-Control: no-cache`.
    fn document_response(self, headers: &HeaderMap) -> Response {
        if !self.embedded {
            return plain_text(
                StatusCode::SERVICE_UNAVAILABLE,
                "SPA assets are not embedded in this build",
            );
        }
        if etag_matches(headers, self.index_etag) {
            return not_modified(self.index_etag, "no-cache");
        }
        build_static_response(
            "text/html; charset=utf-8",
            "no-cache",
            self.index_etag,
            self.index_html,
        )
    }

    /// Build the HTTP response for a request under `/assets/{*path}`.
    ///
    /// Missing or unsafe paths always return a plain-text `404 Not Found` with
    /// `Cache-Control: no-store`, never HTML.
    fn asset_response(self, relative_path: &str, headers: &HeaderMap) -> Response {
        if !is_safe_asset_path(relative_path) {
            return plain_text(StatusCode::NOT_FOUND, "asset not found");
        }
        let lookup = format!("/assets/{relative_path}");
        let Some((_, content_type, etag, bytes)) =
            self.assets.iter().find(|(path, _, _, _)| *path == lookup)
        else {
            return plain_text(StatusCode::NOT_FOUND, "asset not found");
        };
        if etag_matches(headers, etag) {
            return not_modified(etag, "public, max-age=31536000, immutable");
        }
        build_static_response(
            content_type,
            "public, max-age=31536000, immutable",
            etag,
            bytes,
        )
    }

    /// Exercise [`Self::router`] in-process to prove this build embeds a
    /// servable SPA HTML shell and at least one referenced JavaScript asset.
    ///
    /// Runs without opening a listener or touching any product service. Used
    /// by `wyrd-server check-spa`, installer `check_payload`, release bundle
    /// checks, and image verification before publication.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when the SPA is unembedded (`503`),
    /// an entry document returns non-HTML or non-`200`, no `/assets/*.js`
    /// script is referenced, the referenced script fails to serve nonempty
    /// JavaScript, or a missing asset probe falls through to HTML.
    pub async fn verify_embedded(self) -> Result<(), String> {
        const MAX_CHECK_BODY_BYTES: usize = 64 * 1024 * 1024;
        let router = self.router();

        let root_resp = router
            .clone()
            .oneshot(
                Request::get("/")
                    .body(Body::empty())
                    .map_err(|err| format!("failed to build SPA root request: {err}"))?,
            )
            .await
            .map_err(|err| format!("in-process SPA root request failed: {err}"))?;
        if root_resp.status() != StatusCode::OK {
            return Err(format!(
                "embedded SPA root `/` returned {} (expected 200 OK)",
                root_resp.status()
            ));
        }
        let root_ct = root_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !root_ct.starts_with("text/html") {
            return Err(format!(
                "embedded SPA root `/` returned non-HTML content-type {root_ct:?}"
            ));
        }
        let root_bytes = to_bytes(root_resp.into_body(), MAX_CHECK_BODY_BYTES)
            .await
            .map_err(|err| format!("failed to read embedded SPA root body: {err}"))?;
        let html = std::str::from_utf8(&root_bytes)
            .map_err(|err| format!("embedded SPA root `/` is not valid UTF-8: {err}"))?;
        let script_path = extract_spa_script(html).ok_or_else(|| {
            "embedded SPA root `/` does not reference any local `/assets/*.js` script".to_owned()
        })?;

        let asset_resp = router
            .clone()
            .oneshot(
                Request::get(&script_path)
                    .body(Body::empty())
                    .map_err(|err| {
                        format!("failed to build asset request for {script_path}: {err}")
                    })?,
            )
            .await
            .map_err(|err| format!("in-process asset request for {script_path} failed: {err}"))?;
        if asset_resp.status() != StatusCode::OK {
            return Err(format!(
                "embedded SPA asset `{script_path}` returned {} (expected 200 OK)",
                asset_resp.status()
            ));
        }
        let asset_ct = asset_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let is_js = asset_ct.starts_with("text/javascript")
            || asset_ct.starts_with("application/javascript");
        if !is_js {
            return Err(format!(
                "embedded SPA asset `{script_path}` returned non-JavaScript content-type {asset_ct:?}"
            ));
        }
        let asset_bytes = to_bytes(asset_resp.into_body(), MAX_CHECK_BODY_BYTES)
            .await
            .map_err(|err| format!("failed to read embedded SPA asset `{script_path}`: {err}"))?;
        if asset_bytes.is_empty() {
            return Err(format!("embedded SPA asset `{script_path}` is empty"));
        }
        if looks_like_html_fallback(&asset_bytes, &root_bytes) {
            return Err(format!(
                "embedded SPA asset `{script_path}` contains HTML fallback content instead of JavaScript"
            ));
        }

        for page_path in ["/platform", "/platform/ui"] {
            let page_resp = router
                .clone()
                .oneshot(
                    Request::get(page_path)
                        .body(Body::empty())
                        .map_err(|err| format!("failed to build request for {page_path}: {err}"))?,
                )
                .await
                .map_err(|err| format!("in-process request for {page_path} failed: {err}"))?;
            if page_resp.status() != StatusCode::OK {
                return Err(format!(
                    "embedded SPA route `{page_path}` returned {} (expected 200 OK)",
                    page_resp.status()
                ));
            }
            let page_ct = page_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !page_ct.starts_with("text/html") {
                return Err(format!(
                    "embedded SPA route `{page_path}` returned non-HTML content-type {page_ct:?}"
                ));
            }
        }

        let missing_resp = router
            .oneshot(
                Request::get("/assets/__wyrd_missing_asset_probe__.js")
                    .body(Body::empty())
                    .map_err(|err| format!("failed to build missing asset probe: {err}"))?,
            )
            .await
            .map_err(|err| format!("in-process missing asset probe failed: {err}"))?;
        if missing_resp.status() != StatusCode::NOT_FOUND {
            return Err(format!(
                "missing SPA asset probe returned {} (expected 404 Not Found)",
                missing_resp.status()
            ));
        }
        let missing_ct = missing_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if missing_ct.starts_with("text/html") {
            return Err("missing SPA asset probe fell through to HTML".to_owned());
        }

        Ok(())
    }
}

#[path = "spa_manifest.rs"]
mod spa_manifest;

pub use spa_manifest::extract_spa_script;
use spa_manifest::looks_like_html_fallback;

/// Serve the anonymous SPA HTML shell for `/platform/ui/{*path}` sub-pages
/// after rejecting unsafe or dotfile segments.
async fn serve_platform_ui_document(
    State(assets): State<SpaAssets>,
    Path(subpath): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !is_safe_asset_path(&subpath) {
        return plain_text(StatusCode::NOT_FOUND, "page not found");
    }
    assets.document_response(&headers)
}

/// Serve the anonymous SPA HTML shell for non-tenant entry routes.
async fn serve_root_document(State(assets): State<SpaAssets>, headers: HeaderMap) -> Response {
    assets.document_response(&headers)
}

/// Serve the anonymous SPA HTML shell for validated `/t/{tenantKey}` page routes.
async fn serve_tenant_document(
    State(assets): State<SpaAssets>,
    Path(tenant_key): Path<String>,
    headers: HeaderMap,
) -> Response {
    if TenantSlug::new(tenant_key).is_err() {
        return plain_text(StatusCode::NOT_FOUND, "page not found");
    }
    assets.document_response(&headers)
}

/// Serve the anonymous SPA HTML shell for validated `/t/{tenantKey}/.../{id}`
/// detail and short-link page routes.
async fn serve_tenant_resource_document(
    State(assets): State<SpaAssets>,
    Path((tenant_key, resource_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if TenantSlug::new(tenant_key).is_err() || !is_safe_asset_path(&resource_id) {
        return plain_text(StatusCode::NOT_FOUND, "page not found");
    }
    assets.document_response(&headers)
}

/// Serve the anonymous SPA HTML shell for a pull request's review page, named by
/// provider host, stable repository id and pull request number.
async fn serve_pull_request_document(
    State(assets): State<SpaAssets>,
    Path((tenant_key, host, repository_id, number)): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let safe = [&host, &repository_id, &number]
        .into_iter()
        .all(|segment| is_safe_asset_path(segment));
    if TenantSlug::new(tenant_key).is_err() || !safe {
        return plain_text(StatusCode::NOT_FOUND, "page not found");
    }
    assets.document_response(&headers)
}

/// Serve one embedded asset under `/assets/{*path}` or a non-HTML `404`.
async fn serve_asset(
    State(assets): State<SpaAssets>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    assets.asset_response(&path, &headers)
}

/// Construct a `200 OK` static response with caching, ETag, and nosniff headers.
fn build_static_response(
    content_type: &'static str,
    cache_control: &'static str,
    etag: &'static str,
    bytes: &'static [u8],
) -> Response {
    let mut response = (StatusCode::OK, Body::from(bytes)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    response
}

/// Construct a `304 Not Modified` response preserving ETag and cache headers.
fn not_modified(etag: &'static str, cache_control: &'static str) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    response
}

/// Construct a non-HTML plain-text response marked `Cache-Control: no-store`.
fn plain_text(status: StatusCode, message: &'static str) -> Response {
    let mut response = (status, message).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Return whether `If-None-Match` matches `etag` using RFC 9110 weak comparison.
fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    if etag.is_empty() {
        return false;
    }
    let normalized = strip_weak_prefix(etag);
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|raw| raw.split(','))
        .map(str::trim)
        .any(|candidate| candidate == "*" || strip_weak_prefix(candidate) == normalized)
}

/// Strip an optional `W/` weak ETag prefix before comparison.
fn strip_weak_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

/// Return whether a requested `/assets/{*path}` suffix avoids traversal and dotfiles.
fn is_safe_asset_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && !segment.starts_with('.'))
}

#[cfg(test)]
#[path = "../../build.rs"]
mod spa_build;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime};

    use super::*;

    const TEST_ASSETS: SpaAssets = SpaAssets {
        embedded: true,
        index_html:
            b"<!doctype html><script type=\"module\" src=\"/assets/app-abc123.js\"></script>",
        index_etag: "\"index-v1\"",
        assets: &[(
            "/assets/app-abc123.js",
            "text/javascript; charset=utf-8",
            "\"app-abc123\"",
            b"export const ok = true;",
        )],
    };

    const EMPTY_ASSETS: SpaAssets = SpaAssets {
        embedded: false,
        index_html: b"",
        index_etag: "",
        assets: &[],
    };

    /// Set a file's mtime using a standard OS command so tests stay portable and dep-free.
    fn write_with_mtime(path: &std::path::Path, content: &[u8], seconds_ago: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, content).expect("write file");
        let target = SystemTime::now()
            .checked_sub(Duration::from_secs(seconds_ago))
            .expect("valid time");
        let file = fs::File::options()
            .write(true)
            .open(path)
            .expect("open for mtime");
        file.set_modified(target).expect("set mtime");
    }

    #[tokio::test]
    async fn serves_document_and_assets_with_caching_and_304() {
        let app = TEST_ASSETS.router();

        let page = app
            .clone()
            .oneshot(
                Request::get("/t/acme/settings/account")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers()["cache-control"], "no-cache");
        assert_eq!(page.headers()["etag"], "\"index-v1\"");
        assert_eq!(page.headers()["content-type"], "text/html; charset=utf-8");
        assert!(!page.headers().contains_key(header::SET_COOKIE));

        let page_head = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/t/acme/settings/account")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(page_head.status(), StatusCode::OK);
        assert_eq!(page_head.headers()["etag"], "\"index-v1\"");
        assert_eq!(page_head.headers()["cache-control"], "no-cache");
        assert!(
            to_bytes(page_head.into_body(), 1024)
                .await
                .expect("body")
                .is_empty()
        );

        let page_304 = app
            .clone()
            .oneshot(
                Request::get("/t/acme/settings/account")
                    .header(header::IF_NONE_MATCH, "\"index-v1\"")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(page_304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(page_304.headers()["cache-control"], "no-cache");

        let page_head_304 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/t/acme/settings/account")
                    .header(header::IF_NONE_MATCH, "\"index-v1\"")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(page_head_304.status(), StatusCode::NOT_MODIFIED);
        assert!(
            to_bytes(page_head_304.into_body(), 1024)
                .await
                .expect("body")
                .is_empty()
        );

        let asset = app
            .clone()
            .oneshot(
                Request::get("/assets/app-abc123.js")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(asset.status(), StatusCode::OK);
        assert_eq!(
            asset.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(asset.headers()["etag"], "\"app-abc123\"");
        assert_eq!(
            asset.headers()["content-type"],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(asset.headers()["x-content-type-options"], "nosniff");
        let body = to_bytes(asset.into_body(), 1024).await.expect("body");
        assert_eq!(&body[..], b"export const ok = true;");

        let asset_head = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/assets/app-abc123.js")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(asset_head.status(), StatusCode::OK);
        assert_eq!(
            asset_head.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        assert!(
            to_bytes(asset_head.into_body(), 1024)
                .await
                .expect("body")
                .is_empty()
        );

        let asset_304 = app
            .clone()
            .oneshot(
                Request::get("/assets/app-abc123.js")
                    .header(header::IF_NONE_MATCH, "W/\"app-abc123\"")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(asset_304.status(), StatusCode::NOT_MODIFIED);

        let asset_stale_etag_200 = app
            .clone()
            .oneshot(
                Request::get("/assets/app-abc123.js")
                    .header(header::IF_NONE_MATCH, "\"previous-etag-v0\"")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(asset_stale_etag_200.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(asset_stale_etag_200.into_body(), 1024)
                .await
                .expect("body")
                .as_ref(),
            b"export const ok = true;"
        );

        let index_stale_etag_200 = app
            .clone()
            .oneshot(
                Request::get("/")
                    .header(header::IF_NONE_MATCH, "\"previous-index-v0\"")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(index_stale_etag_200.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(index_stale_etag_200.into_body(), 1024)
                .await
                .expect("body")
                .as_ref(),
            TEST_ASSETS.index_html
        );

        let asset_head_304 = app
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/assets/app-abc123.js")
                    .header(header::IF_NONE_MATCH, "W/\"app-abc123\"")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(asset_head_304.status(), StatusCode::NOT_MODIFIED);
        assert!(
            to_bytes(asset_head_304.into_body(), 1024)
                .await
                .expect("body")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn misses_invalid_slugs_and_unembedded_builds_never_return_html() {
        let app = TEST_ASSETS.router();

        // Valid TenantSlug values that match top-level route names are safe under /t/,
        // and /platform, /platform/ui, and registered /platform/ui/* sub-pages serve HTML.
        for path in [
            "/t/assets/settings/account",
            "/t/acme/settings/usage",
            "/t/v1/login",
            "/t/acme/pulls",
            "/t/acme/pulls/github.com/4242/7",
            "/t/acme/repositories",
            "/t/acme/repositories/declare/4242",
            "/t/acme/getting-started",
            "/t/acme/dashboards",
            "/t/acme/dashboards/0198b6a0-0000-7000-8000-000000000001",
            "/t/acme/settings/integrations",
            "/t/acme/settings/people",
            "/t/acme/settings/roles",
            "/t/acme/settings/service-accounts",
            "/t/acme/settings/sign-in",
            "/t/acme/settings/secrets",
            "/t/acme/settings/integrations/notifications",
            "/t/acme/settings/expiration",
            "/t/acme/settings/gateway",
            "/platform",
            "/platform/ui",
            "/platform/ui/callback",
            "/platform/ui/tenants",
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::ACCEPT, "text/html")
                        .body(Body::empty())
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()["content-type"],
                "text/html; charset=utf-8"
            );
        }

        for path in [
            "/assets/absent.js",
            "/assets/.vite/manifest.json",
            "/assets/../secret",
            "/t/Acme/settings/account",
            "/t/acme.corp/login",
            "/t/-bad/login",
            "/t/acme/pulls/..%2Fsecret/4242/7",
            "/platform/tenants",
            "/platform/admins",
            "/platform/browser/session",
            "/platform/telemetry/status",
            "/platform/ui/../tenants",
            "/platform/ui/.hidden",
            "/unknown/route",
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::ACCEPT, "text/html")
                        .body(Body::empty())
                        .expect("request"),
                )
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            let is_html = response
                .headers()
                .get(header::CONTENT_TYPE)
                .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
            assert!(!is_html, "{path} returned HTML");
        }

        let unembedded = EMPTY_ASSETS
            .router()
            .oneshot(Request::get("/").body(Body::empty()).expect("request"))
            .await
            .expect("response");
        assert_eq!(unembedded.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(unembedded.headers()["cache-control"], "no-store");
        assert_eq!(
            unembedded.headers()["content-type"],
            "text/plain; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn verify_embedded_accepts_valid_bundle_and_fails_closed_on_defects() {
        TEST_ASSETS
            .verify_embedded()
            .await
            .expect("valid embedded SPA passes");

        let unembedded_err = EMPTY_ASSETS
            .verify_embedded()
            .await
            .expect_err("unembedded build must fail closed");
        assert!(unembedded_err.contains("503"), "{unembedded_err}");

        let missing_script = SpaAssets {
            embedded: true,
            index_html:
                b"<!doctype html><script type=\"module\" src=\"/assets/missing-1234.js\"></script>",
            index_etag: "\"index-v1\"",
            assets: &[],
        };
        let missing_err = missing_script
            .verify_embedded()
            .await
            .expect_err("missing referenced script must fail closed");
        assert!(missing_err.contains("404"), "{missing_err}");

        let unhashed_script = SpaAssets {
            embedded: true,
            index_html: b"<!doctype html><script type=\"module\" src=\"/assets/app.js\"></script>",
            index_etag: "\"index-v1\"",
            assets: &[(
                "/assets/app.js",
                "text/javascript; charset=utf-8",
                "\"unhashed\"",
                b"export const ok = true;",
            )],
        };
        let unhashed_err = unhashed_script
            .verify_embedded()
            .await
            .expect_err("unhashed script reference must fail closed");
        assert!(
            unhashed_err.contains("does not reference"),
            "{unhashed_err}"
        );

        let html_asset = SpaAssets {
            embedded: true,
            index_html:
                b"<!doctype html><script type=\"module\" src=\"/assets/app-1234.js\"></script>",
            index_etag: "\"index-v1\"",
            assets: &[(
                "/assets/app-1234.js",
                "text/html; charset=utf-8",
                "\"bad\"",
                b"<html>fallback</html>",
            )],
        };
        let html_err = html_asset
            .verify_embedded()
            .await
            .expect_err("HTML content-type on script must fail closed");
        assert!(html_err.contains("non-JavaScript"), "{html_err}");

        // HTML bytes served under a hashed `.js` filename (real build.rs MIME is text/javascript)
        // must also fail closed rather than passing by extension alone.
        let html_in_js_asset = SpaAssets {
            embedded: true,
            index_html:
                b"<!doctype html><script type=\"module\" src=\"/assets/app-abc123.js\"></script>",
            index_etag: "\"index-v1\"",
            assets: &[(
                "/assets/app-abc123.js",
                "text/javascript; charset=utf-8",
                "\"bad-js\"",
                b"<!doctype html><html><body>SPA fallback</body></html>",
            )],
        };
        let html_in_js_err = html_in_js_asset
            .verify_embedded()
            .await
            .expect_err("HTML payload inside a .js asset must fail closed");
        assert!(html_in_js_err.contains("HTML fallback"), "{html_in_js_err}");

        // Non-script `<img src="/assets/fake-1234.js">` and unhashed `<script src="/assets/app.js">`
        // must not satisfy script discovery.
        assert!(extract_spa_script("<html><img src=\"/assets/fake-1234.js\"></html>").is_none());
        assert!(
            extract_spa_script("<html><script src=\"/assets/app.js\"></script></html>").is_none()
        );
        assert_eq!(
            extract_spa_script(
                "<html><script type=\"module\" src=\"/assets/index-1234.js\"></script></html>"
            )
            .as_deref(),
            Some("/assets/index-1234.js")
        );

        // Misleading `data-src` attribute with real JS bytes present must fail closed at runtime too.
        let data_src_asset = SpaAssets {
            embedded: true,
            index_html:
                b"<!doctype html><script type=\"module\" data-src=\"/assets/app-1234.js\"></script>",
            index_etag: "\"index-v1\"",
            assets: &[(
                "/assets/app-1234.js",
                "text/javascript; charset=utf-8",
                "\"v1\"",
                b"console.log('ok');",
            )],
        };
        let data_src_err = data_src_asset
            .verify_embedded()
            .await
            .expect_err("data-src attribute must fail closed in verify_embedded");
        assert!(
            data_src_err.contains("does not reference any local `/assets/*.js` script"),
            "{data_src_err}"
        );

        let empty_asset = SpaAssets {
            embedded: true,
            index_html:
                b"<!doctype html><script type=\"module\" src=\"/assets/app-1234.js\"></script>",
            index_etag: "\"index-v1\"",
            assets: &[(
                "/assets/app-1234.js",
                "text/javascript; charset=utf-8",
                "\"empty\"",
                b"",
            )],
        };
        let empty_err = empty_asset
            .verify_embedded()
            .await
            .expect_err("empty script must fail closed");
        assert!(empty_err.contains("is empty"), "{empty_err}");
    }

    #[test]
    fn build_script_handles_absent_required_stale_and_rebuilt_bundles() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dist = temp.path().join("dist-spa");
        let src = temp.path().join("spa");
        let out = temp.path().join("spa_assets.rs");
        fs::create_dir_all(&src).expect("create src");

        // Absent dist-spa is allowed when WYRD_REQUIRE_SPA is unset.
        let allowed = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: false,
            skip_freshness_check: false,
        })
        .expect("clean server-only build succeeds");
        assert!(!allowed.embedded);
        assert!(
            fs::read_to_string(&out)
                .expect("read out")
                .contains("SPA_EMBEDDED: bool = false")
        );

        // Absent dist-spa fails when WYRD_REQUIRE_SPA=1.
        let required_err = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("required build must fail when missing");
        assert!(
            required_err.contains("pnpm --dir crates/wyrd/wyrd-server/wyrd-ui run build"),
            "{required_err}"
        );

        // Stale dist-spa fails freshness check when a source file is newer than index.html.
        write_with_mtime(&src.join("main.tsx"), b"console.log(1);", 5);
        write_with_mtime(
            &dist.join("index.html"),
            b"<script src=\"/assets/app-111.js\"></script>",
            60,
        );
        write_with_mtime(&dist.join("assets/app-111.js"), b"console.log(0);", 60);
        write_with_mtime(&dist.join(".vite/manifest.json"), b"{}", 60);
        let stale_err = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("stale build must fail");
        assert!(stale_err.contains("stale local SPA build"), "{stale_err}");

        // Rebuilt dist-spa succeeds, excludes .vite/, and emits new hashed asset & ETag.
        write_with_mtime(&src.join("main.tsx"), b"console.log(2);", 60);
        let past_dir = SystemTime::now()
            .checked_sub(Duration::from_secs(60))
            .expect("valid time");
        fs::File::open(&src)
            .expect("open src dir")
            .set_modified(past_dir)
            .expect("backdate src dir");
        write_with_mtime(
            &dist.join("index.html"),
            b"<script src=\"/assets/app-222.js\"></script>",
            5,
        );
        fs::remove_file(dist.join("assets/app-111.js")).expect("remove old asset");
        write_with_mtime(&dist.join("assets/app-222.js"), b"console.log(2);", 5);
        let first = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect("fresh build succeeds");
        assert!(first.embedded);
        assert_eq!(first.asset_paths, vec!["/assets/app-222.js"]);
        let first_rs = fs::read_to_string(&out).expect("read generated");
        assert!(first_rs.contains("/assets/app-222.js"));
        assert!(!first_rs.contains(".vite"));

        // Modifying the asset and rebuilding changes the hashed path and generated ETag.
        fs::remove_file(dist.join("assets/app-222.js")).expect("remove v2 asset");
        write_with_mtime(
            &dist.join("index.html"),
            b"<script src=\"/assets/app-333.js\"></script>",
            1,
        );
        write_with_mtime(&dist.join("assets/app-333.js"), b"console.log(3);", 1);
        let second = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect("rebuilt bundle succeeds");
        assert_eq!(second.asset_paths, vec!["/assets/app-333.js"]);
        let second_rs = fs::read_to_string(&out).expect("read regenerated");
        assert!(second_rs.contains("/assets/app-333.js"));
        assert_ne!(first_rs, second_rs);

        // Real build.rs embedding must reject HTML bytes placed inside a hashed `.js` asset
        // and reject an unhashed script path even when the file exists.
        write_with_mtime(
            &dist.join("assets/app-333.js"),
            b"<!doctype html><html><body>corrupted bundle</body></html>",
            0,
        );
        let html_js_err = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("build.rs must reject HTML fallback inside a .js bundle");
        assert!(html_js_err.contains("HTML fallback"), "{html_js_err}");

        write_with_mtime(
            &dist.join("index.html"),
            b"<script src=\"/assets/unhashed.js\"></script>",
            0,
        );
        write_with_mtime(&dist.join("assets/unhashed.js"), b"console.log(4);", 0);
        let unhashed_err = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("build.rs must reject unhashed script references");
        assert!(unhashed_err.contains("hashed"), "{unhashed_err}");

        // Restore valid hashed bundle for subsequent freshness assertions.
        fs::remove_file(dist.join("assets/unhashed.js")).expect("remove unhashed asset");
        write_with_mtime(
            &dist.join("index.html"),
            b"<script src=\"/assets/app-333.js\"></script>",
            1,
        );
        write_with_mtime(&dist.join("assets/app-333.js"), b"console.log(3);", 1);

        // Lockfile edit fails freshness.
        let lockfile = temp.path().join("pnpm-lock.yaml");
        write_with_mtime(&lockfile, b"lockfileVersion: '9.1'\n", 0);
        write_with_mtime(
            &dist.join("index.html"),
            b"<script src=\"/assets/app-333.js\"></script>",
            5,
        );
        let stale_lock = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone(), lockfile.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("newer lockfile must fail freshness");
        assert!(stale_lock.contains("pnpm-lock.yaml"), "{stale_lock}");

        // Deleting an individually tracked required source path must fail loudly.
        fs::remove_file(&lockfile).expect("delete lockfile");
        let missing_input = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone(), lockfile],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("deleted required input must fail");
        assert!(
            missing_input.contains("missing required SPA source input"),
            "{missing_input}"
        );

        // Missing chunk referenced by index.html must fail even when index.html is fresh.
        fs::remove_file(dist.join("assets/app-333.js")).expect("remove referenced asset");
        let missing_chunk_err = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("missing referenced chunk must fail");
        assert!(
            missing_chunk_err.contains("missing asset /assets/app-333.js"),
            "{missing_chunk_err}"
        );

        // Misleading `data-src` attribute or non-`<script>` tag must fail at build time and runtime.
        assert_eq!(
            extract_spa_script(r#"<script data-src="/assets/app-1234.js"></script>"#),
            None
        );
        assert_eq!(
            extract_spa_script(r#"<scriptfoo src="/assets/app-1234.js"></scriptfoo>"#),
            None
        );
        assert_eq!(
            extract_spa_script(
                r#"<script type="module" data-src="/assets/fake-1.js" src="/assets/app-1234.js"></script>"#
            ),
            Some("/assets/app-1234.js".to_owned())
        );

        write_with_mtime(&dist.join("assets/app-1234.js"), b"console.log(1);", 1);
        write_with_mtime(
            &dist.join("index.html"),
            b"<script data-src=\"/assets/app-1234.js\"></script>",
            1,
        );
        let data_src_err = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("data-src attribute must not satisfy hashed script requirement");
        assert!(
            data_src_err.contains("does not reference any hashed local /assets/*-*.js"),
            "{data_src_err}"
        );

        // Index shell without any local /assets/*.js script must fail.
        write_with_mtime(
            &dist.join("index.html"),
            b"<html><body>empty</body></html>",
            1,
        );
        let missing_script_err = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist.clone(),
            source_paths: vec![src.clone()],
            out_file: out.clone(),
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("shell without script must fail");
        assert!(
            missing_script_err.contains("does not reference any hashed local /assets/*-*.js"),
            "{missing_script_err}"
        );

        // Deleting a source file inside a watched directory updates the dir mtime and fails freshness.
        let extra = src.join("extra.tsx");
        write_with_mtime(&extra, b"export const x = 1;", 120);
        write_with_mtime(
            &dist.join("index.html"),
            b"<script src=\"/assets/app-444.js\"></script>",
            60,
        );
        write_with_mtime(&dist.join("assets/app-444.js"), b"console.log(4);", 60);
        let old_time = SystemTime::now()
            .checked_sub(Duration::from_secs(120))
            .expect("valid time");
        fs::File::open(&src)
            .expect("open dir")
            .set_modified(old_time)
            .expect("backdate dir");
        fs::remove_file(&extra).expect("delete source file");
        let dir_stale_err = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
            dist_dir: dist,
            source_paths: vec![src],
            out_file: out,
            require_spa: true,
            skip_freshness_check: false,
        })
        .expect_err("source deletion must invalidate freshness");
        assert!(
            dir_stale_err.contains("stale local SPA build"),
            "{dir_stale_err}"
        );
    }

    #[tokio::test]
    async fn embedded_spa_serves_expected_dist_bytes_and_etag() {
        let app = SpaAssets::embedded().router();
        let index_resp = app
            .clone()
            .oneshot(Request::get("/").body(Body::empty()).expect("request"))
            .await
            .expect("response");
        if !SPA_EMBEDDED {
            assert_eq!(index_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            return;
        }

        assert_eq!(index_resp.status(), StatusCode::OK);
        assert_eq!(index_resp.headers()["cache-control"], "no-cache");
        assert_eq!(
            index_resp.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        let index_etag = index_resp.headers()["etag"]
            .to_str()
            .expect("index etag")
            .to_owned();
        let index_bytes = to_bytes(index_resp.into_body(), 1024 * 1024)
            .await
            .expect("index bytes");
        let index_html = std::str::from_utf8(&index_bytes).expect("utf-8 html");
        let entry_js = extract_spa_script(index_html).expect("hashed entry js script");

        let asset_resp = app
            .clone()
            .oneshot(
                Request::get(&entry_js)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("GET entry js");
        assert_eq!(asset_resp.status(), StatusCode::OK);
        assert_eq!(
            asset_resp.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        let asset_etag = asset_resp.headers()["etag"]
            .to_str()
            .expect("asset etag")
            .to_owned();
        let asset_bytes = to_bytes(asset_resp.into_body(), 8 * 1024 * 1024)
            .await
            .expect("asset bytes");
        assert!(
            !asset_bytes.is_empty(),
            "embedded entry js must be non-empty"
        );

        let revalidated = app
            .clone()
            .oneshot(
                Request::get(&entry_js)
                    .header(header::IF_NONE_MATCH, &asset_etag)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("conditional GET");
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);

        let stale_asset = app
            .clone()
            .oneshot(
                Request::get(&entry_js)
                    .header(header::IF_NONE_MATCH, "\"stale-previous-asset-etag\"")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("stale conditional asset GET");
        assert_eq!(stale_asset.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(stale_asset.into_body(), 8 * 1024 * 1024)
                .await
                .expect("stale asset bytes")
                .as_ref(),
            asset_bytes.as_ref()
        );

        let stale_index = app
            .oneshot(
                Request::get("/")
                    .header(header::IF_NONE_MATCH, "\"stale-previous-index-etag\"")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("stale conditional index GET");
        assert_eq!(stale_index.status(), StatusCode::OK);
        assert_eq!(stale_index.headers()["etag"], index_etag.as_str());
    }
}
