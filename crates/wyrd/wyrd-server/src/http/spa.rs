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
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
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
            .route("/t/{tenantKey}", get(serve_tenant_document))
            .route("/t/{tenantKey}/login", get(serve_tenant_document))
            .route("/t/{tenantKey}/signup", get(serve_tenant_document))
            .route("/t/{tenantKey}/reset", get(serve_tenant_document))
            .route("/t/{tenantKey}/contact/verify", get(serve_tenant_document))
            .route("/t/{tenantKey}/settings", get(serve_tenant_document))
            .route(
                "/t/{tenantKey}/settings/account",
                get(serve_tenant_document),
            )
            .route(
                "/t/{tenantKey}/settings/gateway",
                get(serve_tenant_document),
            )
            .route("/t/{tenantKey}/verify", get(serve_tenant_document))
            .route("/t/{tenantKey}/pulls", get(serve_tenant_document))
            .route("/t/{tenantKey}/observe", get(serve_tenant_document))
            .route("/t/{tenantKey}/cards", get(serve_tenant_document))
            .route("/t/{tenantKey}/repositories", get(serve_tenant_document))
            .route("/t/{tenantKey}/query", get(serve_tenant_document))
            .route("/t/{tenantKey}/gateway", get(serve_tenant_document))
            .route("/t/{tenantKey}/bifrost", get(serve_tenant_document))
            .route("/t/{tenantKey}/rum", get(serve_tenant_document))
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

    use axum::body::to_bytes;
    use axum::http::Request;
    use tower::ServiceExt as _;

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

        // Valid TenantSlug values that match top-level route names are safe under /t/.
        for path in [
            "/t/assets/settings/account",
            "/t/v1/login",
            "/t/acme/pulls",
            "/t/acme/settings/gateway",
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
        }

        for path in [
            "/assets/absent.js",
            "/assets/.vite/manifest.json",
            "/assets/../secret",
            "/t/Acme/settings/account",
            "/t/acme.corp/login",
            "/t/-bad/login",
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
        assert!(required_err.contains("build:spa"), "{required_err}");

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
            missing_script_err.contains("does not reference any local /assets/*.js script"),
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
        // Backdate src dir itself before removing extra so deletion bumps dir mtime past index.html.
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

    #[test]
    #[ignore = "runs real Vite bundler against wyrd-ui/spa; execute with --run-ignored=all"]
    fn real_vite_rebuild_produces_new_hash_bytes_and_etag() {
        let ui_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("wyrd-ui");
        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("vite.rebuild.config.mts");
        let base_config = ui_dir.join("vite.spa.config.ts");
        let config_src = format!(
            concat!(
                "import base from {:?};\n",
                "const tag = process.env.WYRD_TEST_REBUILD_TAG ?? 'v1';\n",
                "const outDir = process.env.WYRD_TEST_REBUILD_OUT;\n",
                "export default {{\n",
                "  ...base,\n",
                "  plugins: [\n",
                "    ...(base.plugins ?? []),\n",
                "    {{\n",
                "      name: 'wyrd-test-rebuild-tag',\n",
                "      transform(code, id) {{\n",
                "        if (id.endsWith('/spa/main.tsx')) {{\n",
                "          return {{ code: `${{code}}\\nglobalThis.__WYRD_REBUILD_TAG__ = ${{JSON.stringify(tag)}};`, map: null }};\n",
                "        }}\n",
                "        return null;\n",
                "      }},\n",
                "    }},\n",
                "  ],\n",
                "  build: {{ ...(base.build ?? {{}}), outDir, emptyOutDir: true }},\n",
                "}};\n",
            ),
            base_config.to_string_lossy(),
        );
        fs::write(&config_path, config_src).expect("write temp vite config");

        let run_build = |tag: &str| {
            let out_dir = temp.path().join(tag);
            let rs_out = temp.path().join(format!("{tag}.rs"));
            let status = std::process::Command::new("pnpm")
                .current_dir(&ui_dir)
                .args(["exec", "vite", "build", "--config"])
                .arg(&config_path)
                .env("WYRD_TEST_REBUILD_TAG", tag)
                .env("WYRD_TEST_REBUILD_OUT", &out_dir)
                .status()
                .expect("run vite build");
            assert!(status.success(), "vite build failed for {tag}: {status}");
            let summary = spa_build::generate_spa_assets(&spa_build::SpaBuildConfig {
                dist_dir: out_dir.clone(),
                source_paths: Vec::new(),
                out_file: rs_out.clone(),
                require_spa: true,
                skip_freshness_check: true,
            })
            .expect("generate spa assets");
            let index_html = fs::read_to_string(out_dir.join("index.html")).expect("read index");
            let entry_js = summary
                .asset_paths
                .iter()
                .find(|path| {
                    path.starts_with("/assets/index-")
                        && std::path::Path::new(path)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
                })
                .cloned()
                .expect("entry js chunk");
            let js_bytes = fs::read(out_dir.join(entry_js.trim_start_matches('/')))
                .expect("read entry js bytes");
            let generated = fs::read_to_string(rs_out).expect("read generated rs");
            assert!(index_html.contains(&entry_js), "{index_html}");
            (entry_js, js_bytes, generated)
        };

        let (entry_v1, bytes_v1, rs_v1) = run_build("rebuild-v1");
        let (entry_v2, bytes_v2, rs_v2) = run_build("rebuild-v2");
        assert_ne!(entry_v1, entry_v2, "rebuild must produce a new hashed URL");
        assert_ne!(bytes_v1, bytes_v2, "rebuild must produce different bytes");
        assert_ne!(
            rs_v1, rs_v2,
            "rebuild must emit a new generated module/ETag"
        );
        assert!(String::from_utf8_lossy(&bytes_v1).contains("rebuild-v1"));
        assert!(String::from_utf8_lossy(&bytes_v2).contains("rebuild-v2"));
    }
}
