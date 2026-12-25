//! The partly failed notifications the Board journeys read and retry.
//!
//! One Wyrd server runs two scheduled Verifier failures under the real
//! verification runtime against a mock provider. The older one sent fifty HTTP
//! requests, which fill a page of history. The newer one notified three
//! destinations: `audit-trail` was delivered, while the provider failed
//! `release-alerts` and `payments-on-call`, whose retries wait. No runtime is
//! left running, so nothing moves until a journey asks for the retries, which
//! a second runtime then sends after whatever the journey changed.

use std::sync::Arc;
use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_partial_json, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_server::AppState;
use wyrd_server_verification::operators::ProviderEndpoints;
use wyrd_server_verification::runner::EngineScript;
use wyrd_server_verification::{RuntimeLimits, VerificationRuntime};
use wyrd_testing::verification::{VerificationFixture, failing_script};
use wyrd_testing::{Bootstrap, WyrdTestServer};

/// The tenant the deployment serves.
const TENANT: &str = "test-tenant-1";
/// HTTP requests the older failure sent.
const EARLIER: usize = 50;
/// Upper bound on every wait for the runtime.
const WAIT: Duration = Duration::from_mins(2);

/// A server holding one page of deliveries and two that wait to retry.
pub(crate) struct BoardDeliveries {
    /// Wyrd, which runs no queued work of its own.
    server: WyrdTestServer,
    /// Slack at `/slack`, PagerDuty at `/pagerduty`, and HTTP elsewhere.
    provider: MockServer,
    /// Where the browser reaches Wyrd.
    origin: String,
    /// What the journeys need to find the deliveries.
    fixture: Value,
}

/// Sends what is due from one server's state to its mock provider.
struct Sender {
    /// The server's shared state.
    state: AppState,
    /// Reads and moves the dispatch rows.
    assertion: PgPool,
    /// Where the runtime reaches Slack and PagerDuty.
    endpoints: ProviderEndpoints,
}

impl Sender {
    /// Run a verification runtime until `expected` dispatches exist and none
    /// is still to be sent now, failing the next `runs` executions.
    ///
    /// # Panics
    /// Panics when the runtime cannot compose or the dispatches do not settle
    /// within [`WAIT`].
    async fn send(&self, expected: i64, runs: usize) {
        let runtime = VerificationRuntime::builder(self.state.verification_state())
            .limits(RuntimeLimits {
                poll_interval: Duration::from_millis(50),
                ..RuntimeLimits::default()
            })
            .engine_script(if runs == 0 {
                EngineScript::default()
            } else {
                failing_script(runs)
            })
            .provider_endpoints(self.endpoints.clone())
            .build()
            .expect("the runtime composes");
        let stop = CancellationToken::new();
        let running = tokio::spawn(runtime.run(stop.clone()));
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let (all, due): (i64, i64) = sqlx::query_as(
                "SELECT count(*), count(*) FILTER (WHERE status IN ('pending', 'running') \
                    OR (status = 'retrying' AND next_attempt_at <= statement_timestamp())) \
                   FROM wyrd.operator_dispatches",
            )
            .fetch_one(&self.assertion)
            .await
            .expect("dispatches read");
            if (all, due) == (expected, 0) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{all} of {expected} dispatches, {due} still due"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop.cancel();
        running.await.expect("the runtime drains");
    }

    /// Bring every waiting retry due and send it.
    ///
    /// # Panics
    /// Panics when no retry waits or the retries do not settle.
    async fn retry(&self) {
        let due = sqlx::query(
            "UPDATE wyrd.operator_dispatches SET next_attempt_at = statement_timestamp() \
              WHERE status = 'retrying'",
        )
        .execute(&self.assertion)
        .await
        .expect("retries come due");
        assert!(due.rows_affected() > 0, "no retry waits");
        self.send(i64::try_from(EARLIER + 3).expect("count fits"), 0)
            .await;
    }
}

impl BoardDeliveries {
    /// Start the server, fail both Verifiers, and publish what was sent.
    ///
    /// # Panics
    /// Panics when startup, seeding, or the first attempts fail.
    pub(crate) async fn start() -> Self {
        let provider = Self::provider().await;
        let at = |route: &str| {
            format!("{}{route}", provider.uri())
                .parse()
                .expect("provider URL")
        };
        let endpoints = ProviderEndpoints {
            slack: at("/slack"),
            pager_duty: at("/pagerduty"),
        };
        let http = super::identity_ui_e2e::free_addr();
        let grpc = super::identity_ui_e2e::free_addr();
        let origin = format!("http://{http}");
        let server = WyrdTestServer::builder()
            .with_bind_addrs_for_test(http, grpc)
            .with_public_url_for_test(&origin)
            .with_provider_endpoints_for_test(endpoints.clone())
            .start_bound()
            .await
            .expect("the delivery server starts");
        let admin = server
            .bootstrap_service_in_tenant(
                server.data_tenant_id(),
                "board-deliveries-admin",
                &["admin"],
            )
            .await
            .expect("administrator bootstraps");
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("board-deliveries-owner", &["admin"])
            .await
            .expect("owner bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        for body in [
            json!({ "provider": "slack", "name": "ops-slack", "workspace_id": "T0001",
                    "bot_token": "xoxb-board-deliveries" }),
            json!({ "provider": "pager_duty", "name": "ops-pager",
                    "integration_key": "pd-board-deliveries" }),
        ] {
            let created = reqwest::Client::new()
                .post(format!("{origin}/v1/tenants/{TENANT}/operator-connections"))
                .header("x-wyrd-access-token", format!("Bearer {jwt}"))
                .json(&body)
                .send()
                .await
                .expect("connection create responds");
            assert_eq!(created.status(), reqwest::StatusCode::CREATED);
        }

        let seed = VerificationFixture::provision(server.state(), server.data_tenant_id())
            .await
            .expect("tenant provisions");
        let verifier = seed
            .drift_verifier("drift")
            .await
            .expect("verifier registers");
        let sender = Sender {
            state: server.state().clone(),
            assertion: server
                .pg_fixture()
                .superuser_pool()
                .expect("fixture exposes a superuser pool"),
            endpoints,
        };
        let requests: Vec<Value> = (0..EARLIER)
            .map(|index| {
                json!({ "kind": "http", "method": "post",
                        "url": format!("{}/earlier/{index}", provider.uri()) })
            })
            .collect();
        seed.reacting_service("search-service", &verifier, &requests)
            .await
            .expect("the older owner seeds");
        let earlier = i64::try_from(EARLIER).expect("count fits");
        sender.send(earlier, 1).await;
        for (name, channel) in [
            (
                "release-alerts",
                json!({ "kind": "slack", "connection": "ops-slack", "channel_id": "C-RELEASE",
                        "text": "{{verifier_ref}} failed on {{subject_ref}}." }),
            ),
            (
                "payments-on-call",
                json!({ "kind": "pager_duty", "connection": "ops-pager",
                        "route": "payments-east", "severity": "critical",
                        "summary": "{{verifier_ref}} failed on {{subject_ref}}." }),
            ),
            (
                "audit-trail",
                json!({ "kind": "slack", "connection": "ops-slack", "channel_id": "C-AUDIT",
                        "text": "default text" }),
            ),
        ] {
            seed.destination(name, &channel)
                .await
                .expect("destination stores");
        }
        seed.reacting_service(
            "payments-service",
            &verifier,
            &[
                json!({ "kind": "destination", "destination": "release-alerts" }),
                json!({ "kind": "destination", "destination": "payments-on-call" }),
                json!({ "kind": "destination", "destination": "audit-trail",
                        "message": "Record {{execution_id}}." }),
            ],
        )
        .await
        .expect("the newer owner seeds");
        sender.send(earlier + 3, 1).await;
        server.flush_bifrost().await.expect("the outcomes publish");

        let control = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("control port binds");
        let retry_url = format!(
            "http://{}/retry",
            control.local_addr().expect("control address")
        );
        let sender = Arc::new(sender);
        let retry = move || {
            let sender = Arc::clone(&sender);
            async move {
                sender.retry().await;
                axum::http::StatusCode::NO_CONTENT
            }
        };
        let app = axum::Router::new().route("/retry", axum::routing::post(retry));
        tokio::spawn(async move { axum::serve(control, app).await });

        let fixture = json!({
            "server": origin,
            "tenantKey": TENANT,
            "adminKey": admin.api_key().expect("a service has a key").expose_secret(),
            "retryUrl": retry_url,
            "earlier": EARLIER,
        });
        Self {
            server,
            provider,
            origin,
            fixture,
        }
    }

    /// A provider that never takes `C-RELEASE`, fails PagerDuty once, and
    /// accepts everything else.
    async fn provider() -> MockServer {
        let provider = MockServer::start().await;
        Mock::given(path("/slack"))
            .and(body_partial_json(json!({ "channel": "C-RELEASE" })))
            .respond_with(ResponseTemplate::new(503).set_body_string("raw-provider-body"))
            .with_priority(1)
            .mount(&provider)
            .await;
        Mock::given(path("/pagerduty"))
            .respond_with(ResponseTemplate::new(503).set_body_string("raw-provider-body"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&provider)
            .await;
        Mock::given(path("/slack"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
            .mount(&provider)
            .await;
        Mock::given(path("/pagerduty"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "status": "success" })))
            .mount(&provider)
            .await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(204))
            .with_priority(9)
            .mount(&provider)
            .await;
        provider
    }

    /// Where the browser reaches this server.
    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    /// What the journeys need to find the deliveries.
    pub(crate) const fn fixture(&self) -> &Value {
        &self.fixture
    }

    /// Require what the retry journey sent: PagerDuty heard of one dispatch
    /// twice at the route it froze, and the destination the journey disabled
    /// was contacted by its first attempt alone.
    ///
    /// # Panics
    /// Panics when the received requests differ.
    pub(crate) async fn verify_retry(&self) {
        let received: Vec<(String, Value)> = self
            .provider
            .received_requests()
            .await
            .expect("the provider records requests")
            .iter()
            .filter(|request| !request.url.path().starts_with("/earlier/"))
            .map(|request| {
                (
                    request.url.path().to_owned(),
                    serde_json::from_slice(&request.body).expect("JSON body"),
                )
            })
            .collect();
        let pages: Vec<(&Value, &Value)> = received
            .iter()
            .filter(|(route, _)| route == "/pagerduty")
            .map(|(_, body)| {
                (
                    &body["dedup_key"],
                    &body["payload"]["custom_details"]["wyrd_route"],
                )
            })
            .collect();
        assert_eq!(pages.len(), 2, "{pages:?}");
        assert_eq!(pages[0], pages[1]);
        assert_eq!(pages[0].1, "payments-east");
        let released = received
            .iter()
            .filter(|(_, body)| body["channel"] == "C-RELEASE")
            .count();
        assert_eq!(released, 1, "a disabled destination is not contacted");
    }

    /// Stop the server.
    ///
    /// # Panics
    /// Panics when shutdown fails.
    pub(crate) async fn shutdown(self) {
        self.server
            .shutdown()
            .await
            .expect("the delivery server shuts down");
    }
}
