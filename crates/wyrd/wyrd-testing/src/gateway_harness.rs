//! Shared journey harness for the gateway ingress journeys.
//!
//! One bound [`WyrdTestServer`] whose built-in adapters target a local
//! `wiremock` upstream, the callers a journey uses, administration helpers for
//! credentials and deployments, and the assertions every dialect shares:
//! stable refusal envelopes, settled ledger usage, and the operator provider
//! key never accompanied by a caller token upstream.

//! Real-server HTTP protocol journeys for the provider-native gateway ingress.
//!
//! Each journey boots a bound [`WyrdTestServer`] whose built-in Anthropic and
//! Gemini adapters reach one local mock upstream, configures deployments
//! through the public administration routes, and drives the native routes with
//! the headers an unmodified provider SDK sends. It pins native success and
//! stream bytes, fail-closed truncated streams, native refusal envelopes with
//! `wyrd-request-id`, zero upstream calls for every refusal, the provider key
//! (never the caller token) upstream, and ledger usage equal to the mock's.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::time::Duration;

use crate::Bootstrap;
use crate::billing::BillingSimulator;
use crate::server::{WyrdTestServer, WyrdTestServerBuilder};
use reqwest::{Client, Response};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use url::Url;
use wiremock::{MockServer, Request};
use wyrd_client::bifrost::BifrostOptions;
use wyrd_kms::KmsConfig;
use wyrd_runtime::Permission;
use wyrd_spec::auth::GatewayAccess;

/// Anthropic Messages stream with usage in `message_start` and `message_delta`.
pub const ANTHROPIC_EVENTS: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":3}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

/// Anthropic stream that ends before `message_stop`.
pub const ANTHROPIC_TRUNCATED: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_3\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
);

/// Gemini SSE stream whose last event carries the finish reason and usage.
pub const GEMINI_EVENTS: &str = concat!(
    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"h\"}]},\"index\":0}],\"modelVersion\":\"gemini-2.5-flash\"}\r\n\r\n",
    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"i\"}]},\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":2,\"totalTokenCount\":9},\"modelVersion\":\"gemini-2.5-flash\"}\r\n\r\n",
);

/// Gemini SSE stream that ends before any candidate finishes.
pub const GEMINI_TRUNCATED: &str = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"h\"}]},\"index\":0}]}\r\n\r\n";

/// Provider key the tenant administrator submits; only it may reach the
/// upstream.
pub const PROVIDER_KEY: &str = "sk-native-upstream";

/// Deployments the journeys deploy, and so the only ones the invoking principal
/// is granted. It holds no administration permission at all.
const INVOKED_DEPLOYMENTS: [&str; 8] = [
    "openai",
    "anthropic",
    "gemini",
    "vertex",
    "acme-first",
    "acme-second",
    "acme-held",
    "acme-prompt",
];

/// Role name carrying exactly those invoke permissions.
pub const INVOKER_ROLE: &str = "gateway_invoker";

/// One bound server, its mock upstream, and the callers a journey uses.
pub struct Journey {
    /// Bound server whose built-in adapters target `upstream`.
    pub server: WyrdTestServer,
    /// Mock Anthropic and Gemini API.
    pub upstream: MockServer,
    /// Plain HTTP client standing in for the SDK transport.
    pub http: Client,
    /// Server base URL.
    pub base: String,
    /// Access token of the tenant administrator, who configures the gateway
    /// and submits provider keys but is not the principal that invokes.
    pub admin: String,
    /// Access token of an ordinary service holding only the invoke scope its
    /// work needs, the principal every journey calls the gateway as.
    pub caller: String,
    /// Access token of a principal without gateway permissions.
    pub reader: String,
    /// Durable API keys of the admin, caller, and reader, in that order,
    /// re-exchanged for fresh access tokens when the server restarts.
    api_keys: [SecretString; 3],
    /// What the server is configured with beyond its upstream, kept across
    /// restarts.
    options: Options,
}

/// Optional deployment configuration of a journey's server.
#[derive(Clone, Default)]
struct Options {
    /// Price catalog source the server fetches.
    catalog: Option<Url>,
    /// Billing authority whose plans the server sells.
    billing: Option<BillingSimulator>,
}

impl Journey {
    /// Boots the server against a fresh mock upstream and provisions the
    /// principals of the production sequence: a tenant administrator, an
    /// ordinary service granted only [`INVOKED_DEPLOYMENTS`] invoke scope, and
    /// a principal with no gateway permission at all.
    ///
    /// # Panics
    /// Panics when startup, role seeding, bootstrap, or token exchange fails.
    pub async fn start() -> Self {
        Self::start_on(None).await
    }

    /// Boots like [`Self::start`], sealing stored secrets under `kms`
    /// instead of the default generated file key when one is given.
    /// Restarts keep the same `[kms]`.
    ///
    /// # Panics
    /// Panics when startup, role seeding, bootstrap, or token exchange fails.
    pub async fn start_on(kms: Option<KmsConfig>) -> Self {
        Self::start_priced(kms, None).await
    }

    /// Boots like [`Self::start_on`], fetching the price catalog from
    /// `catalog` when one is given, as restarts do too.
    ///
    /// # Panics
    /// Panics when startup, role seeding, bootstrap, or token exchange fails.
    pub async fn start_priced(kms: Option<KmsConfig>, catalog: Option<Url>) -> Self {
        let options = Options {
            catalog,
            billing: None,
        };
        let upstream = MockServer::start().await;
        let mut builder = Self::builder(&upstream, &options);
        if let Some(kms) = kms {
            builder = builder.with_kms_for_test(kms);
        }
        Self::boot(builder, upstream, options).await
    }

    /// Boots like [`Self::start`] on a deployment selling `billing`'s plans,
    /// as restarts do too, so every request is admitted against its
    /// workspace's subscription.
    ///
    /// # Panics
    /// Panics when startup, role seeding, bootstrap, or token exchange fails.
    pub async fn start_selling(billing: BillingSimulator) -> Self {
        let options = Options {
            catalog: None,
            billing: Some(billing),
        };
        let upstream = MockServer::start().await;
        let builder = Self::builder(&upstream, &options);
        Self::boot(builder, upstream, options).await
    }

    /// Boots like [`Self::start`] with the smallest Scribe outbox a server
    /// accepts, so a journey fills its staging share with a few calls.
    ///
    /// # Panics
    /// Panics when startup, role seeding, bootstrap, or token exchange fails.
    pub async fn start_with_smallest_outbox() -> Self {
        let upstream = MockServer::start().await;
        let options = Options::default();
        let builder = Self::builder(&upstream, &options).with_scribe_outbox_capacity_for_test(
            WyrdTestServerBuilder::MIN_SCRIBE_OUTBOX_CAPACITY,
        );
        Self::boot(builder, upstream, options).await
    }

    /// Starts `builder`'s server and provisions the journey's principals.
    ///
    /// # Panics
    /// Panics when startup, role seeding, bootstrap, or token exchange fails.
    async fn boot(builder: WyrdTestServerBuilder, upstream: MockServer, options: Options) -> Self {
        let server = Box::pin(builder.start_bound())
            .await
            .expect("test server starts");
        let invoke: Vec<Permission> = INVOKED_DEPLOYMENTS
            .iter()
            .map(|deployment| {
                Permission::gateway_invoke(GatewayAccess::Deployment {
                    deployment: deployment.parse().expect("deployment name"),
                })
            })
            .collect();
        server
            .seed_role(INVOKER_ROLE, &invoke)
            .await
            .expect("invoker role seeds");
        let api_keys = [
            api_key(&server, "native_admin", &["admin"]).await,
            api_key(&server, "native_caller", &[INVOKER_ROLE]).await,
            api_key(&server, "native_reader", &[]).await,
        ];
        Self::connect(server, upstream, api_keys, options).await
    }

    /// Restarts the server over the same Postgres and storage, as a process
    /// restart does, and re-exchanges the durable API keys for access tokens
    /// signed by the restarted process.
    ///
    /// # Panics
    /// Panics when shutdown, restart, or token exchange fails.
    pub async fn restart(self) -> Self {
        let builder = Self::builder(&self.upstream, &self.options);
        let server = Box::pin(self.server.restart_bound(builder))
            .await
            .expect("test server restarts");
        Self::connect(server, self.upstream, self.api_keys, self.options).await
    }

    /// Invalidation notifications the server's snapshot cache has received.
    pub fn invalidations(&self) -> u64 {
        self.server.state().gateway.snapshot_invalidations()
    }

    /// Waits until the server's snapshot cache has received `invalidations`
    /// notifications in all and has no reload queued or running, so every
    /// committed write has been loaded and prepared in the background.
    ///
    /// # Panics
    /// Panics when the cache does not settle within ten seconds.
    pub async fn settled(&self, invalidations: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let gateway = &self.server.state().gateway;
        while gateway.snapshot_invalidations() < invalidations || !gateway.snapshots_settled() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the gateway snapshot cache never settled"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Server builder whose built-in adapters target `upstream`, configured
    /// with `options`.
    ///
    /// # Panics
    /// Panics when the mock URL does not parse.
    fn builder(upstream: &MockServer, options: &Options) -> WyrdTestServerBuilder {
        let root = Url::parse(&upstream.uri()).expect("mock url");
        let mut builder = WyrdTestServer::builder().with_gateway_provider_root_for_test(root);
        if let Some(catalog) = &options.catalog {
            builder = builder.with_gateway_price_catalog_for_test(catalog.clone());
        }
        if let Some(billing) = &options.billing {
            builder = builder.with_billing_for_test(billing);
        }
        builder
    }

    /// Assembles a journey over a started `server`, exchanging each API key
    /// for an access token.
    ///
    /// # Panics
    /// Panics when the server is unbound or an exchange fails.
    async fn connect(
        server: WyrdTestServer,
        upstream: MockServer,
        api_keys: [SecretString; 3],
        options: Options,
    ) -> Self {
        let base = server.base_url().expect("bound url").to_owned();
        let admin = exchange(&server, &api_keys[0]).await;
        let caller = exchange(&server, &api_keys[1]).await;
        let reader = exchange(&server, &api_keys[2]).await;
        Self {
            server,
            upstream,
            http: Client::new(),
            base,
            admin,
            caller,
            reader,
            api_keys,
            options,
        }
    }

    /// Puts one administration document at `route` as the admin caller and
    /// returns the answer, refusal included.
    ///
    /// # Panics
    /// Panics when the request cannot be sent.
    pub async fn try_put(&self, route: &str, body: Value) -> Response {
        self.try_put_as(&self.admin, route, body).await
    }

    /// Puts one administration document at `route` as the administrator whose
    /// access token is `admin`, in that token's tenant, and returns the
    /// answer, refusal included.
    ///
    /// # Panics
    /// Panics when the request cannot be sent.
    pub async fn try_put_as(&self, admin: &str, route: &str, body: Value) -> Response {
        let tenant = crate::human_login::token_tenant(&self.http, &self.base, admin).await;
        self.http
            .put(format!(
                "{}/v1/tenants/{tenant}/admin/gateway/{route}",
                self.base
            ))
            .header("x-wyrd-access-token", format!("Bearer {admin}"))
            .json(&body)
            .send()
            .await
            .expect("admin request sends")
    }

    /// Puts one administration document at `route` as the admin caller.
    ///
    /// # Panics
    /// Panics when the request fails or is refused.
    pub async fn put(&self, route: &str, body: Value) {
        self.put_as(&self.admin, route, body).await;
    }

    /// Puts one administration document at `route` as the administrator whose
    /// access token is `admin`, in that token's tenant.
    ///
    /// # Panics
    /// Panics when the request fails or is refused.
    pub async fn put_as(&self, admin: &str, route: &str, body: Value) {
        let response = self.try_put_as(admin, route, body).await;
        let status = response.status();
        assert!(
            status.is_success(),
            "{route}: {status} {}",
            response.text().await.unwrap_or_default()
        );
    }

    /// Submits [`PROVIDER_KEY`] as the tenant's managed credential for
    /// `provider` and stores the built-in deployment named `provider`,
    /// serving any model and authenticated by `header`, the order a tenant
    /// administrator follows.
    ///
    /// The two writes are separate requests, not one transaction: a panic
    /// or cancellation after the first leaves the credential stored without
    /// its deployment.
    ///
    /// # Panics
    /// Panics when either request fails to send or is refused.
    pub async fn deploy(&self, provider: &str, header: &str, capabilities: &[&str]) {
        self.deploy_as(&self.admin, provider, header, capabilities)
            .await;
    }

    /// Deploys like [`Self::deploy`] as the administrator whose access token
    /// is `admin`, so the credential and deployment belong to that token's
    /// tenant.
    ///
    /// The credential is stored before the deployment in a separate request,
    /// so a panic or cancellation between them leaves the credential without
    /// its deployment; nothing is rolled back.
    ///
    /// # Panics
    /// Panics when either request fails to send or is refused.
    pub async fn deploy_as(
        &self,
        admin: &str,
        provider: &str,
        header: &str,
        capabilities: &[&str],
    ) {
        let credential = format!("{provider}-key");
        self.put_as(
            admin,
            &format!("provider-credentials/{credential}"),
            json!({
                "name": credential,
                "provider": provider,
                "source": {"managed_secret": {"secret": PROVIDER_KEY}},
            }),
        )
        .await;
        let auth = if header == "authorization" {
            json!({"bearer": {"credential": credential}})
        } else {
            json!({"api_key_header": {"header": header, "credential": credential}})
        };
        self.put_as(
            admin,
            &format!("provider-deployments/{provider}"),
            json!({
                "name": provider,
                "adapter": provider,
                "auth": auth,
                "capabilities": capabilities,
            }),
        )
        .await;
    }

    /// Posts `body` to `route` with `headers`, retrying, as a client does,
    /// the retryable `WYRD_SERVER_503_SERVICE_UNAVAILABLE` a server answers
    /// while it loads a tenant's gateway state in the background.
    ///
    /// # Panics
    /// Panics when the request cannot be sent or the state does not load
    /// within ten seconds.
    pub async fn post(&self, route: &str, headers: &[(&str, String)], body: &Value) -> Response {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let response = self.post_once(route, headers, body).await;
                if response.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE {
                    return response;
                }
                let mut answer = http::Response::builder().status(response.status());
                if let Some(answered) = answer.headers_mut() {
                    *answered = response.headers().clone();
                }
                let bytes = response.bytes().await.expect("refusal body reads");
                if !String::from_utf8_lossy(&bytes).contains("WYRD_SERVER_503_SERVICE_UNAVAILABLE")
                {
                    return Response::from(answer.body(bytes).expect("refusal rebuilds"));
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the tenant's gateway state loads")
    }

    /// Posts `body` to `route` with `headers` once.
    ///
    /// # Panics
    /// Panics when the request cannot be sent.
    pub async fn post_once(
        &self,
        route: &str,
        headers: &[(&str, String)],
        body: &Value,
    ) -> Response {
        let mut request = self.http.post(format!("{}{route}", self.base)).json(body);
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        request.send().await.expect("ingress request sends")
    }

    /// Upstream requests received so far.
    ///
    /// # Panics
    /// Panics when request recording is disabled on the mock upstream.
    pub async fn upstream_calls(&self) -> Vec<Request> {
        self.upstream
            .received_requests()
            .await
            .expect("request recording is on")
    }

    /// Every cell of every `bifrost.gateway.calls` row the tenant of `inspector`
    /// retains, rendered as text, once at least `expected` rows have landed.
    ///
    /// # Panics
    /// Panics when the rows do not land within thirty seconds or the query fails.
    pub async fn captured_calls(&self, inspector: &SecretString, expected: usize) -> Vec<String> {
        use arrow::util::display::{ArrayFormatter, FormatOptions};

        let mut rows = Vec::new();
        for batch in self
            .captured(inspector, "SELECT * FROM bifrost.gateway.calls", expected)
            .await
        {
            let formatters: Vec<_> = batch
                .columns()
                .iter()
                .map(|column| {
                    ArrayFormatter::try_new(column.as_ref(), &FormatOptions::default())
                        .expect("column formats")
                })
                .collect();
            for row in 0..batch.num_rows() {
                rows.push(
                    formatters
                        .iter()
                        .map(|formatter| formatter.value(row).to_string())
                        .collect::<Vec<_>>()
                        .join("\u{1f}"),
                );
            }
        }
        rows
    }

    /// Every row `sql` reads as the tenant of `inspector`, as one JSON object
    /// per row, once at least `expected` rows have landed; see
    /// [`Self::captured`].
    ///
    /// # Panics
    /// Panics when the rows do not land, the query fails, or a row cannot be
    /// rendered as JSON.
    pub async fn captured_json(
        &self,
        inspector: &SecretString,
        sql: &str,
        expected: usize,
    ) -> Vec<Value> {
        let mut writer = arrow::json::ArrayWriter::new(Vec::new());
        for batch in self.captured(inspector, sql, expected).await {
            writer.write(&batch).expect("captured rows write as JSON");
        }
        writer.finish().expect("captured rows finish");
        serde_json::from_slice(&writer.into_inner()).expect("rows are JSON")
    }

    /// The batches `sql` reads as the tenant of `inspector`, once they hold
    /// at least `expected` rows.
    ///
    /// Settles the Scribe outbox and flushes Bifrost before every read, so a
    /// staged capture becomes visible without sleeping on a guess.
    ///
    /// # Panics
    /// Panics when the rows do not land within thirty seconds or the query fails.
    async fn captured(
        &self,
        inspector: &SecretString,
        sql: &str,
        expected: usize,
    ) -> Vec<arrow::array::RecordBatch> {
        let client = wyrd_client::WyrdClient::with_config(wyrd_client::config::ClientConfig {
            grpc: wyrd_client::transport::GrpcConfig {
                endpoint: self.server.grpc_url().expect("gRPC url"),
                connect_retries: 0,
                ..wyrd_client::transport::GrpcConfig::default()
            },
            http: wyrd_client::transport::HttpConfig {
                base_url: self.base.clone(),
                ..wyrd_client::transport::HttpConfig::default()
            },
            credential: Some(inspector.clone()),
            ..wyrd_client::config::ClientConfig::default()
        })
        .expect("inspection client builds");
        let bifrost = wyrd_client::Bifrost::connect_with(&client, BifrostOptions::default())
            .await
            .expect("inspection Bifrost connects");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            self.server
                .await_audit_retained()
                .await
                .expect("the Scribe outbox settles");
            self.server.flush_bifrost().await.expect("Bifrost flushes");
            let result = bifrost.sql(sql, &[]).await.expect("captured calls query");
            let batches = result.batches().to_vec();
            let rows: usize = batches
                .iter()
                .map(arrow::array::RecordBatch::num_rows)
                .sum();
            if rows >= expected {
                return batches;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{expected} captured calls never landed: {rows}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Waits for every gateway call task to finish.
    ///
    /// A call is accounted and captured on its tracked task after its last
    /// byte reaches the caller, so its capture is staged once the tracker
    /// drains. The bound covers a capture outage, where the task waits out the
    /// embedded client's own bounded publication retry.
    ///
    /// # Panics
    /// Panics when the tasks do not drain within thirty seconds.
    pub async fn drain_calls(&self) {
        let tasks = self.server.state().gateway.tasks();
        tasks.close();
        tokio::time::timeout(Duration::from_secs(30), tasks.wait())
            .await
            .expect("gateway tasks drain");
        tasks.reopen();
    }

    /// Drains the call tasks, then reads the `attempt_count` and settled
    /// `usage` of the tenant's first `expected` answered (not refused)
    /// captured calls, oldest first, `usage` null when unknown.
    ///
    /// A call's usage is recorded only on its captured row, so the journey
    /// stores a `metadata` capture policy before its calls. Refused calls are
    /// captured too; [`Self::refused_calls`] reads them.
    ///
    /// # Panics
    /// Panics when the tasks do not drain, the rows do not land, or a row
    /// cannot be read as JSON.
    pub async fn settled_calls(&self, expected: usize) -> Vec<(u64, Value)> {
        self.drain_calls().await;
        let mut writer = arrow::json::ArrayWriter::new(Vec::new());
        for batch in self
            .captured(
                &self.api_keys[0],
                "SELECT attempt_count, usage FROM bifrost.gateway.calls \
                 WHERE NOT refused ORDER BY started_at",
                expected,
            )
            .await
        {
            writer.write(&batch).expect("captured rows write as JSON");
        }
        writer.finish().expect("captured rows finish");
        let rows: Vec<Value> = serde_json::from_slice(&writer.into_inner()).expect("rows are JSON");
        rows.into_iter()
            .map(|row| {
                (
                    row["attempt_count"].as_u64().expect("attempt count"),
                    row.get("usage").cloned().unwrap_or(Value::Null),
                )
            })
            .collect()
    }

    /// The settled `usage` of the tenant's first `expected` answered
    /// captured calls, oldest first; see [`Self::settled_calls`].
    ///
    /// # Panics
    /// Panics as [`Self::settled_calls`] does.
    pub async fn settled_usage(&self, expected: usize) -> Vec<Value> {
        self.settled_calls(expected)
            .await
            .into_iter()
            .map(|(_, usage)| usage)
            .collect()
    }

    /// Drains the call tasks, then reads the refused calls the tenant of
    /// `inspector` captured, oldest first, once `expected` have landed: each
    /// row's `error_code`, `attempt_count` and, when recorded, `usage` and
    /// `cost`, so a caller can assert a refusal dispatched and cost nothing.
    ///
    /// # Panics
    /// Panics when the tasks do not drain or the rows do not land.
    pub async fn refused_calls(&self, inspector: &SecretString, expected: usize) -> Vec<Value> {
        self.drain_calls().await;
        self.captured_json(
            inspector,
            "SELECT error_code, attempt_count, usage, cost FROM bifrost.gateway.calls \
             WHERE refused ORDER BY started_at",
            expected,
        )
        .await
    }

    /// Stores the `metadata` capture policy, which records every later call's
    /// usage on its captured row.
    ///
    /// # Panics
    /// Panics when the policy is refused.
    pub async fn capture_metadata(&self) {
        self.put(
            "capture-policy",
            json!({"mode": "metadata", "payload_fields": []}),
        )
        .await;
    }
}

/// Mints an access token for a service principal holding `roles`.
///
/// # Panics
/// Panics when bootstrap returns a user or token exchange fails.
pub async fn token(server: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
    exchange(server, &api_key(server, name, roles).await).await
}

/// Bootstraps a service principal holding `roles` and returns its durable API
/// key.
///
/// # Panics
/// Panics when bootstrap fails or returns a user.
pub async fn api_key(server: &WyrdTestServer, name: &str, roles: &[&str]) -> SecretString {
    let Bootstrap::Machine { api_key, .. } = server
        .bootstrap_service(name, roles)
        .await
        .expect("service bootstraps")
    else {
        panic!("service bootstrap returned a user principal");
    };
    SecretString::from(api_key.expose_secret().to_owned())
}

/// Exchanges `key` for an access token signed by `server`.
///
/// # Panics
/// Panics when the exchange fails.
pub async fn exchange(server: &WyrdTestServer, key: &SecretString) -> String {
    server
        .exchange_api_key(key)
        .await
        .unwrap_or_else(|error| panic!("api key exchanges: {error}"))
}

/// Waits for the next UTC minute when less than `needed` of the current one
/// remains, so calls made within `needed` share one admission window.
///
/// Gateway request and token limits count in fixed calendar-minute windows
/// stamped by the server's clock, which in these journeys is this host's; two
/// calls straddling a minute boundary are counted in separate windows.
///
/// # Panics
/// Panics when the system clock is before the Unix epoch.
pub async fn within_one_limit_window(needed: Duration) {
    let into = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("invariant: the system clock is after the Unix epoch")
        .as_millis()
        % 60_000;
    let remaining = Duration::from_millis(u64::try_from(60_000 - into).unwrap_or(60_000));
    if remaining < needed {
        tokio::time::sleep(remaining).await;
    }
}

/// Token usage list the ledger records.
pub fn tokens(input: u64, output: u64) -> Value {
    json!([
        {"dimension": "input_tokens", "unit": "tokens", "quantity": input.to_string()},
        {"dimension": "output_tokens", "unit": "tokens", "quantity": output.to_string()},
    ])
}

/// Asserts `response` is a gateway refusal with `status`, `wyrd-request-id`,
/// and the stable Wyrd `code` that `code_of` reads from a well-formed native
/// envelope, returning the body.
///
/// # Panics
/// Panics when the status, request id, envelope, or code differs.
pub async fn refusal(
    response: Response,
    status: u16,
    code: &str,
    code_of: fn(&Value) -> Option<&str>,
) -> Value {
    let actual = response.status().as_u16();
    let request_id = response.headers().contains_key("wyrd-request-id");
    let body: Value = response.json().await.expect("refusal is JSON");
    assert_eq!((actual, code_of(&body)), (status, Some(code)), "{body}");
    assert!(request_id, "refusal carries wyrd-request-id: {body}");
    body
}

/// Wyrd code of an `OpenAI` error envelope, or `None` when `body` is not one.
pub fn openai_code(body: &Value) -> Option<&str> {
    let error = &body["error"];
    (error["type"].is_string() && error["message"].is_string())
        .then(|| error["code"].as_str())
        .flatten()
}

/// Wyrd code of an Anthropic error envelope, or `None` when `body` is not one.
pub fn anthropic_code(body: &Value) -> Option<&str> {
    let error = &body["error"];
    (body["type"] == "error" && error["type"].is_string() && error["message"].is_string())
        .then(|| error["code"].as_str())
        .flatten()
}

/// Wyrd code of a Google error envelope's `ErrorInfo`, or `None` when `body`
/// is not one.
pub fn google_code(body: &Value) -> Option<&str> {
    let error = &body["error"];
    let info = &error["details"][0];
    (error["code"].is_u64()
        && error["message"].is_string()
        && error["status"].is_string()
        && info["@type"] == "type.googleapis.com/google.rpc.ErrorInfo"
        && info["domain"] == "wyrd")
        .then(|| info["reason"].as_str())
        .flatten()
}

/// Asserts no upstream request carried `token` and every one carried the
/// operator's provider key in `header`.
///
/// # Panics
/// Panics when a caller credential leaks or the provider key is missing.
pub fn assert_provider_credentials(calls: &[Request], header: &str, expected: &str, token: &str) {
    for call in calls {
        assert_eq!(
            call.headers
                .get(header)
                .and_then(|value| value.to_str().ok()),
            Some(expected),
            "{:?}",
            call.headers
        );
        for (name, value) in &call.headers {
            let value = value.to_str().unwrap_or_default();
            assert!(!value.contains(token), "caller token forwarded in {name}");
            assert!(
                !name.as_str().starts_with("x-wyrd"),
                "wyrd header forwarded: {name}"
            );
        }
        assert!(
            !call.url.as_str().contains(token),
            "caller token in {}",
            call.url
        );
    }
}

/// How long a timed upstream holds each answer so provider wait is
/// distinguishable from the gateway's own work.
pub const UPSTREAM_DELAY: Duration = Duration::from_millis(50);

/// One Chat Completions request body addressing `model`.
#[must_use]
pub fn chat(model: &str) -> Value {
    json!({
        "model": model,
        "max_completion_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    })
}

/// Stores one `openai_compatible` deployment named `name` serving any model,
/// whose routes live under `prefix` of the journey's mock upstream.
///
/// # Panics
/// Panics when the deployment administration request is refused.
pub async fn deploy_compatible(journey: &Journey, name: &str, prefix: &str) {
    deploy_at(
        journey,
        &journey.admin,
        name,
        &format!("{}{prefix}/v1", journey.upstream.uri()),
    )
    .await;
}

/// Stores `admin`'s tenant deployment `name`, serving any model from
/// `base_url`, authenticated with `none`.
///
/// # Panics
/// Panics when the deployment administration request is refused.
pub async fn deploy_at(journey: &Journey, admin: &str, name: &str, base_url: &str) {
    journey
        .put_as(
            admin,
            &format!("provider-deployments/{name}"),
            json!({
                "name": name,
                "adapter": {"openai_compatible": {"base_url": base_url}},
                "auth": "none",
                "capabilities": ["chat_completions"],
            }),
        )
        .await;
}

/// Delta of `family` restricted to `labels` from `before` to `after`.
#[must_use]
pub fn metric_delta(
    before: &crate::metrics::Metrics,
    after: &crate::metrics::Metrics,
    family: &str,
    labels: &[&str],
) -> f64 {
    after.sum(family, labels) - before.sum(family, labels)
}
