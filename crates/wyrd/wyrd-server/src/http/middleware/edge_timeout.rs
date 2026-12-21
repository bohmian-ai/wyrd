//! Protected-edge request timeout with a staged handoff for routes that own a
//! longer deadline.
//!
//! Every protected request is bounded by `LimitsConfig::timeout` while it holds
//! a concurrency slot. `POST /v1/tenants/{tenantKey}/query`,
//! `POST /v1/tenants/{tenantKey}/verification/execute`, and
//! `POST /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/bulk-load`
//! are staged: body collection (or header validation for streaming routes),
//! authentication, and admission stay under that generic timer, but once the
//! handler hands the request to the work that carries its own deadline —
//! Oracle dispatch for a query, the Verifier engine for a direct execution, or
//! `BulkIngest`'s idle-read timeout for a streaming bulk load — the generic
//! timer stops racing it. That deadline then owns the rest of the request's
//! timing and cleanup.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request};
use tokio_util::sync::CancellationToken;
use tower::timeout::error::Elapsed;
use tower::{BoxError, Layer, Service};

use crate::http::tenant_resource;

/// Tenant resource of the public SQL query route.
const QUERY_PATH: &str = "query";

/// Tenant resource of the direct verification route, whose engine owns a
/// 60-second deadline.
const EXECUTE_PATH: &str = "verification/execute";

/// Tenant resource of the queued verification route, whose runner owns
/// admission.
const ENQUEUE_PATH: &str = "verification/enqueue";

/// Reports whether `path` matches the tenant-scoped Bifrost streaming
/// bulk-load route `/v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/bulk-load`
/// with non-empty `namespace` and `name` segments.
#[must_use]
pub(crate) fn is_bifrost_bulk_load_path(path: &str) -> bool {
    let Some(resource) = tenant_resource(path) else {
        return false;
    };
    let mut segments = resource.split('/');
    matches!(
        (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ),
        (
            Some("bifrost"),
            Some("tables"),
            Some(ns),
            Some(name),
            Some("bulk-load"),
            None,
        ) if !ns.is_empty() && !name.is_empty()
    )
}

/// Reports whether `request` is `POST` to the tenant resource `resource`,
/// under any tenant key.
fn is_post_to<B>(request: &Request<B>, resource: &str) -> bool {
    request.method() == Method::POST && tenant_resource(request.uri().path()) == Some(resource)
}

/// Reports whether `request` is `POST` to the Bifrost streaming bulk-load route.
fn is_post_bulk_load<B>(request: &Request<B>) -> bool {
    request.method() == Method::POST && is_bifrost_bulk_load_path(request.uri().path())
}

/// Reports whether `request` waits in its owner's admission rather than the
/// generic protected edge: the public SQL query (Oracle's tenant-fair queue),
/// verification execute and enqueue (hosted admission over process memory), or
/// Bifrost bulk load (`BulkIngest`'s process-wide concurrency permit). Edge
/// capacity passes these straight through.
pub(crate) fn owns_admission<B>(request: &Request<B>) -> bool {
    is_post_to(request, QUERY_PATH)
        || is_post_to(request, EXECUTE_PATH)
        || is_post_to(request, ENQUEUE_PATH)
        || is_post_bulk_load(request)
}

/// Reports whether `request`'s edge timer is staged: the public query, a
/// direct verification execution, or a Bifrost streaming bulk load.
fn is_staged<B>(request: &Request<B>) -> bool {
    is_post_to(request, QUERY_PATH)
        || is_post_to(request, EXECUTE_PATH)
        || is_post_bulk_load(request)
}

/// Request extension that ends the generic edge timer for one staged request.
///
/// Inserted only on staged routes. The handler calls [`Self::hand_off`]
/// immediately before the work that captures the request's own deadline;
/// dropping it without a handoff leaves the edge timer armed.
#[derive(Clone, Debug)]
pub struct EdgeTimer {
    /// Sticky handoff signal observed by the edge future.
    handoff: CancellationToken,
}

impl EdgeTimer {
    /// Stops the generic edge timer so the request's own deadline governs the rest.
    ///
    /// Idempotent: repeated calls have no further effect.
    pub fn hand_off(&self) {
        self.handoff.cancel();
    }
}

/// Tower layer applying [`EdgeTimeout`] with the protected edge's limit.
#[derive(Clone, Copy, Debug)]
pub struct EdgeTimeoutLayer {
    /// Generic per-request limit from `LimitsConfig::timeout`.
    timeout: Duration,
}

impl EdgeTimeoutLayer {
    /// Creates a layer bounding every protected request by `timeout`.
    #[must_use]
    pub const fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

impl<S> Layer<S> for EdgeTimeoutLayer {
    /// Staged timeout service placed around the protected body-limit,
    /// authentication, and route stack.
    type Service = EdgeTimeout<S>;

    /// Wraps `inner` with the staged edge timer.
    fn layer(&self, inner: S) -> Self::Service {
        EdgeTimeout {
            inner,
            timeout: self.timeout,
        }
    }
}

/// Service enforcing the generic edge timeout, staged for the routes
/// [`is_staged`] selects.
#[derive(Clone, Debug)]
pub struct EdgeTimeout<S> {
    /// Wrapped body-limit, authentication, and route stack.
    inner: S,
    /// Generic per-request limit from `LimitsConfig::timeout`.
    timeout: Duration,
}

/// Boxed response future returned by [`EdgeTimeout`].
type EdgeFuture<T> = Pin<Box<dyn Future<Output = Result<T, BoxError>> + Send + 'static>>;

impl<S> Service<Request<Body>> for EdgeTimeout<S>
where
    S: Service<Request<Body>>,
    S::Error: Into<BoxError>,
    S::Future: Send + 'static,
{
    /// Response produced unchanged by the wrapped protected stack.
    type Response = S::Response;
    /// Boxed error carrying either an inner-stack failure or edge [`Elapsed`],
    /// which the outer error handler maps to the request-timeout problem.
    type Error = BoxError;
    /// Future racing the inner call against the edge limit until completion
    /// or a staged route's handoff.
    type Future = EdgeFuture<S::Response>;

    /// Delegates readiness to the wrapped stack.
    ///
    /// # Errors
    ///
    /// Returns the wrapped stack's readiness failure, boxed.
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    /// Races the wrapped call against the edge limit until completion or, for a
    /// staged route, until its handler hands the request off.
    ///
    /// Expiry drops the in-flight call, cancelling pre-handoff work, and returns
    /// [`Elapsed`] for the existing request-timeout problem mapping.
    ///
    /// # Errors
    ///
    /// The returned future resolves to the wrapped stack's failure, boxed, or to
    /// [`Elapsed`] when the edge limit passes before completion or handoff.
    fn call(&mut self, mut request: Request<Body>) -> Self::Future {
        let handoff = is_staged(&request).then(|| {
            let handoff = CancellationToken::new();
            request.extensions_mut().insert(EdgeTimer {
                handoff: handoff.clone(),
            });
            handoff
        });
        let response = self.inner.call(request);
        let timeout = self.timeout;
        Box::pin(async move {
            tokio::pin!(response);
            let handed_off = async {
                match &handoff {
                    Some(handoff) => handoff.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                result = &mut response => return result.map_err(Into::into),
                () = handed_off => {}
                () = tokio::time::sleep(timeout) => return Err(Elapsed::new().into()),
            }
            response.await.map_err(Into::into)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::{Layer, ServiceExt, service_fn};

    use super::{
        EdgeTimeoutLayer, EdgeTimer, is_bifrost_bulk_load_path, is_staged, owns_admission,
    };

    fn request(method: Method, path: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("static test request")
    }

    /// The Bifrost bulk-load path matcher accepts only the exact tenant-scoped
    /// `/v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/bulk-load`
    /// shape with non-empty namespace and table name.
    #[test]
    fn bulk_load_path_matcher_checks_exact_segments() {
        assert!(is_bifrost_bulk_load_path(
            "/v1/tenants/acme/bifrost/tables/datasets/hits/bulk-load"
        ));
        assert!(is_bifrost_bulk_load_path(
            "/v1/tenants/acme/bifrost/tables/bifrost.datasets/hits/bulk-load"
        ));

        for non_matching in [
            "/v1/bifrost/tables/datasets/hits/bulk-load",
            "/v1/tenants/acme/bifrost/tables/datasets/hits",
            "/v1/tenants/acme/bifrost/tables/datasets/bulk-load",
            "/v1/tenants/acme/bifrost/tables//hits/bulk-load",
            "/v1/tenants/acme/bifrost/tables/datasets//bulk-load",
            "/v1/tenants/acme/bifrost/tables/datasets/hits/bulk-load/",
            "/v1/tenants/acme/bifrost/tables/datasets/hits/bulk-load/extra",
            "/v2/tenants/acme/bifrost/tables/datasets/hits/bulk-load",
            "/v1/tenants/acme/bifrost/tables/datasets/hits/load",
        ] {
            assert!(
                !is_bifrost_bulk_load_path(non_matching),
                "unexpected match for {non_matching}"
            );
        }
    }

    /// `POST /v1/tenants/{tenantKey}/bifrost/tables/{namespace}/{name}/bulk-load`
    /// is both staged and owner-admitted; non-POST methods and non-matching
    /// paths are neither.
    #[test]
    fn bulk_load_route_is_staged_and_owner_admitted_for_post_only() {
        let post_ok = request(
            Method::POST,
            "/v1/tenants/acme/bifrost/tables/datasets/hits/bulk-load",
        );
        assert!(is_staged(&post_ok));
        assert!(owns_admission(&post_ok));

        let get_same = request(
            Method::GET,
            "/v1/tenants/acme/bifrost/tables/datasets/hits/bulk-load",
        );
        assert!(!is_staged(&get_same));
        assert!(!owns_admission(&get_same));

        let post_other = request(
            Method::POST,
            "/v1/tenants/acme/bifrost/tables/datasets/hits",
        );
        assert!(!is_staged(&post_other));
        assert!(!owns_admission(&post_other));
    }

    /// `EdgeTimeoutLayer` attaches [`EdgeTimer`] to `POST` bulk-load requests
    /// and lets them outlive the generic edge timeout once handed off.
    ///
    /// # Panics
    ///
    /// Panics if the timer extension is missing or the handed-off request times
    /// out prematurely.
    #[tokio::test]
    async fn bulk_load_edge_timer_hands_off_cleanly() {
        let service = EdgeTimeoutLayer::new(Duration::from_millis(25)).layer(service_fn(
            |req: Request<Body>| async move {
                let timer = req
                    .extensions()
                    .get::<EdgeTimer>()
                    .cloned()
                    .expect("EdgeTimer extension attached for staged bulk-load route");
                timer.hand_off();
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok::<_, Infallible>(())
            },
        ));

        service
            .oneshot(request(
                Method::POST,
                "/v1/tenants/acme/bifrost/tables/datasets/hits/bulk-load",
            ))
            .await
            .expect("handed-off bulk load outlives generic edge timeout");
    }
}
