//! Production UI identity journey host.
//!
//! Starts two real Wyrd server replicas over one Postgres on bound sockets,
//! with nothing configured for sign-in, seeds an SSO tenant (Active Keycloak
//! connection), an OIDC-off tenant (API keys only), three switch tenants (two
//! on the same Keycloak issuer, one on Dex, a different provider), and a
//! provider-replacement tenant (Active first realm, replaced by the second
//! Keycloak realm through the settings page), starts two production
//! BFF processes (`node build`) configured as `wyrd init` configures
//! them, with the public origin set and `/auth/*` forwarded to their server —
//! the first in front of replica A over loopback HTTP, the second in front of
//! replica B only through a Node TLS terminator whose certificate the
//! repository's test CA issues and the BFF trusts — and runs the Vitest HTTP journey
//! `app/lib/server/auth/production-auth.integration.test.ts` against them. The
//! journey drives both BFFs over HTTP like a browser behind a TCP load
//! balancer, reaching every `/auth/*` route only through a BFF's public
//! origin; no Vitest mock stands in for the BFF or the server. Rust owns every
//! browser session in Postgres; the BFFs hold none, so the journey also signs
//! in on one replica, uses the session on the other, and on a BFF replica it
//! starts only after sign-in.
//!
//! Ignored so the family lanes, which start no identity provider or BFF, skip
//! it visibly; `mise run test:identity:ui` builds the UI and runs it.
//!
//! `production_ui_nginx_journey` drives the same browser flow through the
//! official image's nginx public origin instead; its lane,
//! `mise run test:identity:ui:container`, builds and serves that image.
//!
//! Every connection is activated as a deployment would: staged, tested
//! through one real provider sign-in returned to the server's callback, and
//! activated with the tenant's recovery key.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use wyrd_testing::bifrost::peer_ca::BifrostPeerCa;
use wyrd_testing::github::{GithubAppMock, PullRequest};
use wyrd_testing::{WyrdTestServer, WyrdTestServerBuilder, provider_sign_in};

use super::pg_github_pull_requests::{INSTALLATION, REPOSITORY, install};

/// Keycloak realm issuer the lane's compose service serves.
fn keycloak_issuer() -> String {
    std::env::var("WYRD_KEYCLOAK_ISSUER")
        .unwrap_or_else(|_| "http://localhost:8180/realms/wyrd-test".to_owned())
}

/// Dex issuer the lane's compose service serves: the journey's second,
/// different provider.
fn dex_issuer() -> String {
    std::env::var("WYRD_DEX_ISSUER").unwrap_or_else(|_| "http://localhost:5556".to_owned())
}

/// A provider account a connection test signs in as: `(username, password)`.
type ProviderUser = (&'static str, &'static str);

/// Keycloak's `alice`, present in both realms.
const KEYCLOAK_ALICE: ProviderUser = ("alice", "alice-password");

/// Dex's static password-database user.
const DEX_ALICE: ProviderUser = ("alice@wyrd.test", "wyrd-test");

/// The fixture SSO tenant's route key.
const SSO_TENANT: &str = "test-tenant-1";
/// The seeded OIDC-off tenant's route key.
const API_KEY_TENANT: &str = "ui-oidc-off";
/// Switch tenant whose Active connection is Keycloak.
const SWITCH_KEYCLOAK_TENANT: &str = "ui-switch-keycloak";
/// Switch tenant whose Active connection is Dex.
const SWITCH_SECOND_TENANT: &str = "ui-switch-second";
/// Switch tenant on the same Keycloak issuer and client as
/// [`SWITCH_KEYCLOAK_TENANT`], for same-issuer cross-tenant refusal.
const SWITCH_PEER_TENANT: &str = "ui-switch-peer";
/// Tenant whose first-realm connection is replaced by the second realm
/// through settings.
const REPLACEMENT_TENANT: &str = "ui-replace";

/// A journey child process (a BFF replica or the TLS terminator) killed when
/// the journey ends, however it ends.
struct Bff {
    /// The running `node` process.
    child: Child,
    /// The origin the process listens on.
    url: String,
}

impl Drop for Bff {
    /// Kill and reap the process so no child outlives the journey.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An unused loopback port.
///
/// # Panics
/// Panics when no port can be bound.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("loopback port binds")
        .local_addr()
        .expect("bound port has an address")
        .port()
}

/// The UI package directory.
fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("wyrd-ui")
}

/// Start one production BFF replica against `server_url` at public `origin`,
/// configured as `wyrd init` configures it (the public origin is set,
/// never read from request headers), and wait until it answers. `extra_ca` is the
/// PEM file Node adds to its trust store, so a replica given the TLS
/// terminator's `https:` origin verifies it through the ordinary native
/// `fetch` path. `extra_env` adds deployment settings to the process.
///
/// # Panics
/// Panics when the build output is missing or the process never answers.
async fn start_bff(
    server_url: &str,
    origin: &str,
    extra_ca: Option<&std::path::Path>,
    extra_env: &[(&str, &str)],
) -> Bff {
    let ui = ui_dir();
    assert!(
        ui.join("build/index.js").is_file(),
        "build the UI first: pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build"
    );
    let port = free_port();
    let mut node = Command::new("node");
    if let Some(ca) = extra_ca {
        node.env("NODE_EXTRA_CA_CERTS", ca);
    }
    let child = node
        .arg("build")
        .current_dir(&ui)
        .env("HOST", "127.0.0.1")
        .env("PORT", port.to_string())
        .env("ORIGIN", origin)
        .env("WYRD_SERVER_URL", server_url)
        .envs(extra_env.iter().copied())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("node starts the BFF");
    let bff = Bff {
        child,
        url: format!("http://127.0.0.1:{port}"),
    };
    let client = reqwest::Client::new();
    for _ in 0..100 {
        if client.get(format!("{}/", bff.url)).send().await.is_ok() {
            return bff;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("BFF on port {port} never answered");
}

/// The client-address header the official image names: its bundled nginx
/// states each visitor's TCP address in `X-Real-IP`, replacing any value the
/// browser sent.
const CLIENT_ADDRESS_HEADER: &str = "x-real-ip";

/// A production BFF started as the official image starts it is the trusted
/// ingress of its server: behind the bundled nginx, which states each
/// visitor in `X-Real-IP`, it carries that visitor's address to a replica
/// trusting the BFF's loopback peer, on both its page-action calls and its
/// forwarded `/auth/*` requests. Each distinct visitor fails into its own
/// password source window, never the BFF's own address, and a forwarding
/// chain the browser forges chooses no window.
///
/// # Panics
/// Panics when the replica or BFF fails to start or a stored window differs.
async fn bff_preserves_trusted_sources(srv: &WyrdTestServer, origin: &str) {
    let replica = Box::pin(
        srv.start_bound_replica(
            WyrdTestServerBuilder::default()
                .with_public_url_for_test(origin)
                .with_trusted_ingress_for_test(&["127.0.0.1/32", "::1/128"], CLIENT_ADDRESS_HEADER),
        ),
    )
    .await
    .expect("trusted-ingress replica starts");
    let bff = start_bff(
        replica.base_url().expect("bound replica has a URL"),
        origin,
        None,
        // The client-address settings the official entrypoint passes its BFF:
        // its entry reads the visitor from the header the server trusts.
        &[
            ("WYRD_CLIENT_ADDRESS_HEADER", CLIENT_ADDRESS_HEADER),
            ("ADDRESS_HEADER", CLIENT_ADDRESS_HEADER),
        ],
    )
    .await;
    let tenant = srv.pg_fixture().tenant_slug().to_owned();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client builds");
    for visitor in ["198.51.100.31", "198.51.100.32"] {
        client
            .post(format!("{}/t/{tenant}/login", bff.url))
            .header("origin", origin)
            .header(CLIENT_ADDRESS_HEADER, visitor)
            .header("x-forwarded-for", "203.0.113.9")
            .form(&[
                ("intent", "password"),
                ("username", "nobody"),
                ("password", "not-the-password"),
            ])
            .send()
            .await
            .expect("the BFF answers the sign-in action");
    }
    client
        .post(format!("{}/auth/browser/password/login", bff.url))
        .header("origin", origin)
        .header(CLIENT_ADDRESS_HEADER, "198.51.100.33")
        .header("x-forwarded-for", "203.0.113.9")
        .json(&json!({ "tenant": tenant, "username": "nobody", "password": "not-the-password" }))
        .send()
        .await
        .expect("the BFF forwards the sign-in request");
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let windows: Vec<(String, i32)> = sqlx::query_as(
        "SELECT subject, failures FROM wyrd.auth_password_attempts \
          WHERE scope = 'source' ORDER BY subject",
    )
    .fetch_all(&superuser)
    .await
    .expect("source windows read");
    assert_eq!(
        windows,
        [
            ("198.51.100.31".to_owned(), 1),
            ("198.51.100.32".to_owned(), 1),
            ("198.51.100.33".to_owned(), 1),
        ],
        "each visitor fails into its own window"
    );
    drop(bff);
    replica
        .shutdown()
        .await
        .expect("trusted-ingress replica shuts down");
}

/// Node TLS terminator: accepts TLS with `TLS_KEY`/`TLS_CERT` on `TLS_PORT`
/// (dual-stack, so `localhost` resolves either way) and pipes each connection
/// to the loopback server on `UPSTREAM_PORT`.
const TLS_TERMINATOR_JS: &str = "\
const tls = require('node:tls'), net = require('node:net'), fs = require('node:fs');\
const env = process.env;\
tls.createServer({ key: fs.readFileSync(env.TLS_KEY), cert: fs.readFileSync(env.TLS_CERT) }, (client) => {\
  const upstream = net.connect(Number(env.UPSTREAM_PORT), '127.0.0.1');\
  client.on('error', () => upstream.destroy());\
  upstream.on('error', () => client.destroy());\
  client.pipe(upstream).pipe(client);\
}).listen(Number(env.TLS_PORT));";

/// Front the bound server with a TLS terminator whose `localhost` leaf is
/// issued by the repository's test certificate authority, and return it with
/// the CA file a BFF must trust.
///
/// A BFF reaches Wyrd over `https:` off loopback; this gives one BFF a real
/// trusted TLS hop to its server replica.
///
/// # Panics
/// Panics when the material cannot be minted or written, or the terminator
/// never accepts connections.
async fn start_tls_terminator(server_url: &str, material: &std::path::Path) -> (Bff, PathBuf) {
    let upstream = reqwest::Url::parse(server_url)
        .expect("server URL parses")
        .port()
        .expect("bound server URL names its port");
    let tls = BifrostPeerCa::generate("localhost")
        .expect("test CA generates")
        .materialize(material, "ui-server")
        .expect("TLS material writes");
    let port = free_port();
    let child = Command::new("node")
        .args(["-e", TLS_TERMINATOR_JS])
        .env("TLS_KEY", &tls.private_key_path)
        .env("TLS_CERT", &tls.certificate_path)
        .env("TLS_PORT", port.to_string())
        .env("UPSTREAM_PORT", upstream.to_string())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("node starts the TLS terminator");
    let terminator = Bff {
        child,
        url: format!("https://localhost:{port}"),
    };
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return (terminator, tls.ca_path);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("TLS terminator on port {port} never accepted");
}

/// Call one authenticated JSON route on the bound server as reached at the
/// public `host`, as the gateway forwards it.
///
/// # Panics
/// Panics when the request fails or does not return `200`.
async fn call(
    server: &str,
    host: &str,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Value,
) -> Value {
    let response = reqwest::Client::new()
        .request(method, format!("{server}{path}"))
        .header("x-forwarded-host", host)
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .json(&body)
        .send()
        .await
        .expect("server answers");
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    assert!(status.is_success(), "{path} returned {status}: {body}");
    body
}

/// Exchange an API key for an access token over HTTP.
///
/// # Panics
/// Panics when the exchange fails.
async fn access_token(server: &str, api_key: &str) -> String {
    let body: Value = reqwest::Client::new()
        .post(format!("{server}/auth/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", api_key),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
        .expect("token endpoint answers")
        .json()
        .await
        .expect("token body is JSON");
    body["access_token"]
        .as_str()
        .unwrap_or_else(|| panic!("api key exchanges: {body}"))
        .to_owned()
}

/// The public Keycloak `wyrd-human` connection, granting `admin` to
/// `wyrd-admins`, `editor` to `wyrd-editors`, and `viewer` to `wyrd-viewers`.
fn keycloak_connection() -> Value {
    json!({
        "issuer": keycloak_issuer(),
        "client_id": "wyrd-human",
        "client_auth": "Public",
        "claim_mapping": { "subject": "sub", "email": "email", "groups": "groups" },
        "group_role_map": {
            "wyrd-admins": ["admin"],
            "wyrd-editors": ["editor"],
            "wyrd-viewers": ["viewer"],
        },
    })
}

/// The public Dex `wyrd-human` connection. Dex asserts no groups, so its
/// users hold no roles.
fn dex_connection() -> Value {
    json!({
        "issuer": dex_issuer(),
        "client_id": "wyrd-human",
        "client_auth": "Public",
        "claim_mapping": { "subject": "sub", "email": "email" },
    })
}

/// Stage, test, and activate `connection` as the tenant's Active human
/// connection, using `admin_key` as both caller and recovery key.
///
/// The test returns a provider authorization URL; `user` signs in there, and
/// the provider's return is sent to the server's `/auth/callback` as the
/// gateway routes it, which marks the candidate tested before activation.
///
/// # Panics
/// Panics when any step fails.
async fn activate_connection(
    server: &str,
    host: &str,
    slug: &str,
    admin_key: &str,
    connection: Value,
    user: ProviderUser,
) {
    let token = access_token(server, admin_key).await;
    let candidate = call(
        server,
        host,
        &token,
        reqwest::Method::PUT,
        &format!("/v1/tenants/{slug}/identity/oidc/candidate"),
        connection,
    )
    .await;
    let revision = candidate["revision"].clone();
    let begun = call(
        server,
        host,
        &token,
        reqwest::Method::POST,
        &format!("/v1/tenants/{slug}/identity/oidc/candidate/test"),
        json!({ "expected_revision": revision }),
    )
    .await;
    let authorization_url: reqwest::Url = begun["authorization_url"]
        .as_str()
        .expect("test returns an authorization URL")
        .parse()
        .expect("authorization URL parses");
    let (_, callback) = authorization_url
        .query_pairs()
        .find(|(name, _)| name == "redirect_uri")
        .expect("the sign-in names the deployment callback");
    let returned = provider_sign_in(&authorization_url, user.0, user.1, &callback).await;
    let reply = reqwest::Client::new()
        .get(format!(
            "{server}/auth/callback?{}",
            returned.query().unwrap_or_default()
        ))
        .send()
        .await
        .expect("callback answers");
    let status = reply.status();
    let page = reply.text().await.unwrap_or_default();
    assert!(
        status.is_success() && page.contains("Connection test complete"),
        "the test sign-in completes: {status} {page}"
    );
    call(
        server,
        host,
        &token,
        reqwest::Method::POST,
        &format!("/v1/tenants/{slug}/identity/oidc/candidate/activate"),
        json!({ "expected_revision": revision, "recovery_api_key": admin_key }),
    )
    .await;
}

/// Seed tenant `slug` with a headless `admin` owner and activate `connection`
/// for it, testing it as `user`; returns the owner's API key, the tenant's
/// recovery credential.
///
/// # Panics
/// Panics when seeding, bootstrapping, or activation fails.
async fn sso_tenant(
    srv: &WyrdTestServer,
    server: &str,
    host: &str,
    slug: &str,
    connection: Value,
    user: ProviderUser,
) -> String {
    let tenant = srv.seed_tenant(slug).await.expect("tenant seeds");
    let owner = srv
        .bootstrap_service_in_tenant(tenant, &format!("{slug}-owner"), &["admin"])
        .await
        .expect("tenant owner bootstraps");
    let key = owner
        .api_key()
        .expect("owner key")
        .expose_secret()
        .to_owned();
    activate_connection(server, host, slug, &key, connection, user).await;
    key
}

/// The production UI journey over two BFF replicas in front of two Wyrd
/// replicas.
///
/// Each browser session is an opaque Rust-owned cookie the server resolves
/// on every request, so logout, deactivation, and connection replacement end
/// a session at once on every replica; no BFF caches a token to outlive them.
///
/// # Panics
/// Panics when any setup step fails or the Vitest journey does not pass.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Keycloak and a built UI; run via `mise run test:identity:ui`"]
async fn production_ui_bff_journey() {
    let host = format!("localhost:{}", free_port());
    let origin = format!("http://{host}");
    let srv = WyrdTestServerBuilder::default()
        .with_public_url_for_test(&origin)
        .start_bound()
        .await
        .expect("server starts");
    let server = srv.base_url().expect("bound server has a URL").to_owned();
    let replica = Box::pin(
        srv.start_bound_replica(WyrdTestServerBuilder::default().with_public_url_for_test(&origin)),
    )
    .await
    .expect("server replica starts");
    let replica_url = replica
        .base_url()
        .expect("bound replica has a URL")
        .to_owned();

    let sso_admin = srv
        .bootstrap_service_in_tenant(srv.data_tenant_id(), "ui-sso-admin", &["admin"])
        .await
        .expect("sso admin bootstraps");
    let sso_admin_key = sso_admin
        .api_key()
        .expect("admin key")
        .expose_secret()
        .to_owned();
    activate_connection(
        &server,
        &host,
        "test-tenant-1",
        &sso_admin_key,
        keycloak_connection(),
        KEYCLOAK_ALICE,
    )
    .await;

    let off = srv.seed_tenant(API_KEY_TENANT).await.expect("tenant seeds");
    let off_admin = srv
        .bootstrap_service_in_tenant(off, "ui-off-admin", &["admin"])
        .await
        .expect("oidc-off admin bootstraps");
    let off_reader = srv
        .bootstrap_service_in_tenant(off, "ui-off-reader", &["viewer"])
        .await
        .expect("oidc-off reader bootstraps");

    sso_tenant(
        &srv,
        &server,
        &host,
        SWITCH_KEYCLOAK_TENANT,
        keycloak_connection(),
        KEYCLOAK_ALICE,
    )
    .await;
    sso_tenant(
        &srv,
        &server,
        &host,
        SWITCH_SECOND_TENANT,
        dex_connection(),
        DEX_ALICE,
    )
    .await;
    let peer_owner_key = sso_tenant(
        &srv,
        &server,
        &host,
        SWITCH_PEER_TENANT,
        keycloak_connection(),
        KEYCLOAK_ALICE,
    )
    .await;
    let replacement_owner_key = sso_tenant(
        &srv,
        &server,
        &host,
        REPLACEMENT_TENANT,
        keycloak_connection(),
        KEYCLOAK_ALICE,
    )
    .await;

    // BFF 0 reaches server replica A over loopback HTTP; BFF 1 reaches
    // replica B only through a trusted TLS origin, so every journey step it
    // serves crosses a real TLS hop to the other server replica.
    let material = std::env::temp_dir().join(format!("wyrd-ui-tls-{}", uuid::Uuid::new_v4()));
    let (terminator, ca) = start_tls_terminator(&replica_url, &material).await;
    let first = start_bff(&server, &origin, None, &[]).await;
    let second = start_bff(&terminator.url, &origin, Some(&ca), &[]).await;
    bff_preserves_trusted_sources(&srv, &origin).await;
    let fixture = json!({
        "origin": origin,
        "servers": [server, replica_url],
        "bffs": [first.url, second.url],
        "ssoTenant": SSO_TENANT,
        "apiKeyTenant": API_KEY_TENANT,
        "ssoAdminKey": sso_admin_key,
        "offAdminKey": off_admin.api_key().expect("admin key").expose_secret(),
        "offReaderKey": off_reader.api_key().expect("reader key").expose_secret(),
        "switchTenants": {
            "keycloak": SWITCH_KEYCLOAK_TENANT,
            "second": SWITCH_SECOND_TENANT,
            "peer": SWITCH_PEER_TENANT,
        },
        "replacementTenant": REPLACEMENT_TENANT,
        "replacementOwnerKey": replacement_owner_key,
        "peerOwnerKey": peer_owner_key,
        "users": {
            "admin": { "username": "alice", "password": "alice-password" },
            "reader": { "username": "bob", "password": "wyrd-test" },
            "dex": { "login": DEX_ALICE.0, "password": DEX_ALICE.1 },
        },
    });

    let mut vitest = Command::new("pnpm");
    vitest
        .current_dir(ui_dir())
        .args([
            "exec",
            "vitest",
            "run",
            "app/lib/server/auth/production-auth.integration.test.ts",
        ])
        .env("WYRD_UI_INTEGRATION", "1")
        .env("WYRD_UI_JOURNEY", fixture.to_string());
    if let Ok(filter) = std::env::var("WYRD_UI_FILTER") {
        vitest.args(["-t", &filter]);
    }
    let status = tokio::task::spawn_blocking(move || vitest.status())
        .await
        .expect("vitest task joins")
        .expect("vitest runs");
    drop((first, second, terminator));
    let _ = std::fs::remove_dir_all(&material);
    replica.shutdown().await.expect("server replica shuts down");
    srv.shutdown().await.expect("server shuts down");
    assert!(
        status.success(),
        "the production UI journey failed: {status}"
    );
}

/// Establish the deployment's platform root and exchange its disclosed
/// credential for an operator bearer token at the bound `server`, as an
/// operator does once after installing.
///
/// # Panics
/// Panics when initialization discloses no credential or the exchange fails.
async fn operator_token(srv: &WyrdTestServer, server: &str) -> String {
    let mut disclosure = Vec::new();
    wyrd_server::boot::init::initialize_platform_root(&srv.operator_pool(), &mut disclosure)
        .await
        .expect("the deployment initializes");
    let disclosed = String::from_utf8(disclosure).expect("the disclosure is UTF-8");
    let root = disclosed
        .lines()
        .find(|line| line.starts_with("wyrd_global_"))
        .expect("initialization discloses its credential");
    let body: Value = reqwest::Client::new()
        .post(format!("{server}/auth/platform/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", root),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
        .expect("token endpoint answers")
        .json()
        .await
        .expect("token body is JSON");
    body["access_token"]
        .as_str()
        .unwrap_or_else(|| panic!("the platform credential exchanges: {body}"))
        .to_owned()
}

/// Settings → Usage in a real Chromium through a production BFF in front of
/// one bound Wyrd server.
///
/// A seeded tenant's administrator writes three labels of 6 logical bytes
/// through the SDK and the pod records their usage. The Vitest journey
/// `app/lib/server/usage.integration.test.ts` signs in on the tenant's API key
/// page as a member holding only `usage:read` and asserts the exact totals and
/// export, the legend selection across Table and Chart, one page-data load per
/// month change and none per view change, the refusal of a viewer, and the
/// session's tenant boundary. The
/// host then makes the deployment's accounting unreadable and runs the
/// journey's `unavailable` phase, which must show the outage, never zero.
///
/// # Panics
/// Panics when setup fails or either Vitest phase does not pass.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a built UI; run via `mise run test:identity:ui`"]
async fn usage_ui_journey() {
    use wyrd_client::bifrost::{BifrostOptions, Correlation, TableConfig};
    use wyrd_client::config::ClientConfig;
    use wyrd_client::transport::config::{GrpcConfig, HttpConfig};
    use wyrd_client::{Bifrost, WyrdClient};

    let host = format!("localhost:{}", free_port());
    let origin = format!("http://{host}");
    let srv = WyrdTestServerBuilder::default()
        .with_public_url_for_test(&origin)
        .start_bound()
        .await
        .expect("server starts");
    let server = srv.base_url().expect("bound server has a URL").to_owned();
    let tenant = srv.seed_tenant("ui-usage").await.expect("tenant seeds");
    srv.seed_tenant("ui-usage-other")
        .await
        .expect("tenant seeds");
    let key = |bootstrap: wyrd_testing::Bootstrap| {
        bootstrap
            .api_key()
            .expect("a service has a key")
            .expose_secret()
            .to_owned()
    };
    let admin_key = key(srv
        .bootstrap_service_in_tenant(tenant, "ui-usage-admin", &["admin"])
        .await
        .expect("admin bootstraps"));
    let viewer_key = key(srv
        .bootstrap_service_in_tenant(tenant, "ui-usage-viewer", &["viewer"])
        .await
        .expect("viewer bootstraps"));
    // A member holding only `usage:read`, granted as the administrator grants one.
    let reader = srv
        .bootstrap_service_in_tenant(tenant, "ui-usage-reader", &[])
        .await
        .expect("a member bootstraps");
    let token = access_token(&server, &admin_key).await;
    call(
        &server,
        &host,
        &token,
        reqwest::Method::PUT,
        "/v1/tenants/ui-usage/access/roles/usage_reader",
        json!({ "operations": [{ "resource": "usage", "action": "read" }] }),
    )
    .await;
    call(
        &server,
        &host,
        &token,
        reqwest::Method::POST,
        "/v1/tenants/ui-usage/access/bindings",
        json!({
            "subject": { "principal": { "id": reader.id(), "kind": "service" } },
            "role": "usage_reader",
            "scope": "all",
        }),
    )
    .await;
    let reader_key = key(reader);
    let usage_password = "usage journey human password 2026";
    for (username, role) in [
        ("ui-usage-admin-human", "admin"),
        ("ui-usage-viewer-human", "viewer"),
        ("ui-usage-reader-human", "usage_reader"),
    ] {
        call(
            &server,
            &host,
            &token,
            reqwest::Method::POST,
            "/v1/tenants/ui-usage/principals/users",
            json!({
                "username": username,
                "password": usage_password,
                "assignments": [{ "role": role, "scope": "all" }],
            }),
        )
        .await;
    }
    let admin = WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: server.clone(),
            ..HttpConfig::default()
        },
        grpc: GrpcConfig {
            endpoint: srv.grpc_url().expect("bound server has a gRPC URL"),
            ..GrpcConfig::default()
        },
        credential: Some(admin_key.clone().into()),
        ..ClientConfig::default()
    })
    .expect("client builds");
    let labels = Bifrost::connect_with(
        &admin,
        BifrostOptions {
            table: Some(
                TableConfig::from_json_schema(
                    "bifrost.datasets.usage_labels",
                    &json!({
                        "type": "object",
                        "properties": { "label": { "type": "string" } },
                        "required": ["label"],
                    }),
                )
                .expect("table declares"),
            ),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("writer connects");
    labels.register().await.expect("table registers");
    for label in ["a", "bb", "ccc"] {
        labels
            .insert(
                serde_json::to_vec(&json!({ "label": label })).expect("row encodes"),
                Correlation::default(),
            )
            .expect("row inserts");
    }
    labels.shutdown().await.expect("writer drains");
    srv.project_usage().await.expect("usage is recorded");

    let bff = start_bff(&server, &origin, None, &[]).await;
    let fixture = json!({
        "origin": origin,
        "server": server,
        "bff": bff.url,
        "tenant": "ui-usage",
        "otherTenant": "ui-usage-other",
        "adminKey": admin_key,
        "viewerKey": viewer_key,
        "readerKey": reader_key,
        "adminUser": { "username": "ui-usage-admin-human", "password": usage_password },
        "viewerUser": { "username": "ui-usage-viewer-human", "password": usage_password },
        "readerUser": { "username": "ui-usage-reader-human", "password": usage_password },
    });
    let phase = |name: &str| {
        let mut vitest = Command::new("pnpm");
        vitest
            .current_dir(ui_dir())
            .args([
                "exec",
                "vitest",
                "run",
                "app/lib/server/usage.integration.test.ts",
                "-t",
                &format!("^{name}:"),
            ])
            .env("WYRD_UI_INTEGRATION", "1")
            .env("WYRD_UI_USAGE", fixture.to_string());
        vitest
    };
    let run = |mut vitest: Command| async move {
        tokio::task::spawn_blocking(move || vitest.status())
            .await
            .expect("vitest task joins")
            .expect("vitest runs")
    };
    let available = run(phase("available")).await;
    sqlx::query("DELETE FROM vala.usage_accounting")
        .execute(srv.operator_pool().pool())
        .await
        .expect("accounting becomes unreadable");
    let unavailable = run(phase("unavailable")).await;
    drop(bff);
    srv.shutdown().await.expect("server shuts down");
    assert!(
        available.success(),
        "the usage UI journey failed: {available}"
    );
    assert!(
        unavailable.success(),
        "the unavailable usage UI journey failed: {unavailable}"
    );
}

/// The password of each board tenant's local User, `<service>-human`.
const BOARD_HUMAN_PASSWORD: &str = "board journey human password";

/// One board tenant's seed: its route key, the service its records name,
/// its Verifier's name, and how many logs and executions it holds.
struct BoardSeed {
    tenant: &'static str,
    service: &'static str,
    severity: &'static str,
    verifier: &'static str,
    records: usize,
}

/// POST `body` to `path` as `token` under a fresh idempotency key and return
/// the JSON reply.
///
/// # Panics
/// Panics when the request fails or does not succeed.
async fn post(server: &str, token: &str, path: &str, body: Value) -> Value {
    let response = reqwest::Client::new()
        .post(format!("{server}{path}"))
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .header("Idempotency-Key", uuid::Uuid::now_v7().to_string())
        .json(&body)
        .send()
        .await
        .expect("server answers");
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    assert!(status.is_success(), "{path} returned {status}: {body}");
    body
}

/// Seed one board tenant through public HTTP: `records` OTLP log records,
/// one every 30 seconds back from `now_ns`, alternating `seed.severity` and
/// `ERROR` past the first, a root span of its own trace at each record's
/// instant, named like it and alternating `OK` and `ERROR` the same way,
/// `records` direct verifications of its
/// Verifier against version 1.0.0 of its Prompt (which also has a 2.0.0),
/// failing every third, up to 51 refused Gateway calls each naming its own
/// model, a local password User `<service>-human` holding
/// `viewer`, and one saved Dashboard over its logs whose
/// authored panel order (trend, total, errors) differs from its saved visual
/// order (total and errors above trend); its Verifier then gains a 2.0.0.
/// Returns the tenant and its journey fixture entry: route key, service,
/// Verifier, record count, admin key, the verified Prompt's 1.0.0 uid and
/// the Dashboard's id.
///
/// # Panics
/// Panics when any seed write is refused.
async fn seed_board(
    srv: &WyrdTestServer,
    server: &str,
    seed: &BoardSeed,
    now_ns: i64,
) -> (wyrd_spec::ids::DataTenantId, Value) {
    let tenant = srv.seed_tenant(seed.tenant).await.expect("tenant seeds");
    for (namespace, table) in [("traces", "spans"), ("logs", "records")] {
        srv.ensure_builtin_table_for_test(tenant, namespace, table)
            .await
            .expect("signal table provisions");
    }
    let admin_key = srv
        .bootstrap_service_in_tenant(tenant, &format!("{}-admin", seed.tenant), &["admin"])
        .await
        .expect("admin bootstraps")
        .api_key()
        .expect("a service has a key")
        .expose_secret()
        .to_owned();
    let records: Vec<Value> = (0..seed.records)
        .map(|index| {
            let severity = if index % 2 == 1 {
                "ERROR"
            } else {
                seed.severity
            };
            json!({
                "timeUnixNano": (now_ns - 30_000_000_000 * i64::try_from(index + 1).expect("a seeded record index fits i64")).to_string(),
                "severityText": severity,
                "body": { "stringValue": format!("{}-{index:03}", seed.service) },
            })
        })
        .collect();
    let logs = reqwest::Client::new()
        .post(format!("{server}/v1/logs"))
        .header("x-wyrd-api-key", &admin_key)
        .json(&json!({ "resourceLogs": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": seed.service } }] },
            "scopeLogs": [{ "scope": { "name": "board" }, "logRecords": records }],
        }] }))
        .send()
        .await
        .expect("OTLP answers");
    assert!(logs.status().is_success(), "logs ingest: {}", logs.status());
    // One root span per record, at the same instant: its own trace, named
    // like the record, `index + 1` ms long, and an error past the first
    // alternate one.
    let spans: Vec<Value> = (0..seed.records)
        .map(|index| {
            let ordinal = i64::try_from(index + 1).expect("a seeded span index fits i64");
            let start = now_ns - 30_000_000_000 * ordinal;
            json!({
                "traceId": format!("{:016x}{:016x}", seed.service.len(), index + 1),
                "spanId": format!("{:016x}", index + 1),
                "name": format!("{}-{index:03}", seed.service),
                "kind": 2,
                "startTimeUnixNano": start.to_string(),
                "endTimeUnixNano": (start + 1_000_000 * ordinal).to_string(),
                "status": { "code": if index % 2 == 1 { 2 } else { 1 } },
            })
        })
        .collect();
    let traces = reqwest::Client::new()
        .post(format!("{server}/v1/traces"))
        .header("x-wyrd-api-key", &admin_key)
        .json(&json!({ "resourceSpans": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": seed.service } }] },
            "scopeSpans": [{ "scope": { "name": "board" }, "spans": spans }],
        }] }))
        .send()
        .await
        .expect("OTLP answers");
    assert!(
        traces.status().is_success(),
        "traces ingest: {}",
        traces.status()
    );

    let token = access_token(server, &admin_key).await;
    post(
        server,
        &token,
        &format!("/v1/tenants/{}/principals/users", seed.tenant),
        json!({
            "username": format!("{}-human", seed.service),
            "password": BOARD_HUMAN_PASSWORD,
            "assignments": [{ "role": "viewer", "scope": "all" }],
        }),
    )
    .await;
    // Each refused Gateway call still records its requested model, so 51
    // models give Gateway Overview's 50-row model table a second page.
    for index in 0..seed.records.min(51) {
        let answer = reqwest::Client::new()
            .post(format!("{server}/v1/chat/completions"))
            .bearer_auth(&token)
            .json(
                &json!({ "model": format!("board/m{index:02}"), "max_completion_tokens": 16,
                "messages": [{ "role": "user", "content": "hi" }] }),
            )
            .send()
            .await
            .expect("gateway answers");
        assert_eq!(
            answer.status(),
            reqwest::StatusCode::NOT_FOUND,
            "an undeployed model is refused"
        );
    }
    let prompt = |version: &str| {
        json!({ "apiVersion": "wyrd/v1", "kind": "Prompt",
            "metadata": { "name": format!("{}-prompt", seed.service), "version": version },
            "spec": { "provider": "openai", "model": "gpt-4o", "messages": [{ "role": "user", "content": version }] },
            "artifacts": [] })
    };
    let subject = post(
        server,
        &token,
        &format!("/v1/tenants/{}/cards", seed.tenant),
        json!({ "submissions": [prompt("1.0.0")] }),
    )
    .await;
    let verifier = post(server, &token, &format!("/v1/tenants/{}/cards", seed.tenant), json!({ "submissions": [
        { "apiVersion": "wyrd/v1", "kind": "Verifier",
          "metadata": { "name": seed.verifier, "version": "1.0.0" },
          "spec": { "inputs": { "answer": { "type": "json" } }, "requirements": [{
              "id": "answer-is-one", "statement": "The answer is one.",
              "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1 } }] },
          "artifacts": [] },
    ] })).await;
    post(
        server,
        &token,
        &format!("/v1/tenants/{}/cards", seed.tenant),
        json!({ "submissions": [prompt("2.0.0")] }),
    )
    .await;
    let uid = |declared: Value| {
        declared["outcomes"][0]["card_ref"]["uid"]
            .as_str()
            .unwrap_or_else(|| panic!("no uid in {declared}"))
            .to_owned()
    };
    let (subject, verifier) = (uid(subject), uid(verifier));
    for index in 0..seed.records {
        post(server, &token, &format!("/v1/tenants/{}/verification/execute", seed.tenant), json!({
            "verifier_card_uid": verifier,
            "card_uid": subject,
            "inputs": { "answer": { "kind": "json", "value": if index % 3 == 2 { 2 } else { 1 } } },
        })).await;
    }
    // A later version of the Verifier, so an execution's Card link must pin the one it ran.
    post(server, &token, &format!("/v1/tenants/{}/cards", seed.tenant), json!({ "submissions": [
        { "apiVersion": "wyrd/v1", "kind": "Verifier",
          "metadata": { "name": seed.verifier, "version": "2.0.0" },
          "spec": { "inputs": { "answer": { "type": "json" } }, "requirements": [{
              "id": "answer-is-one", "statement": "The answer is one.",
              "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1 } }] },
          "artifacts": [] },
    ] })).await;
    let window = "time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz";
    let ranged = json!([{ "binding": "range_start" }, { "binding": "range_end" }]);
    let stat = |sql: String| {
        json!({ "inline": { "visualization": { "type": "stat", "y": "records" },
            "query": { "inline": { "sql": sql, "parameters": ranged } } } })
    };
    let panels = json!([
        { "id": "trend", "title": "Records per bucket", "layout": { "x": 0, "y": 6, "w": 12, "h": 6 },
          "chart": { "inline": { "visualization": { "type": "timeseries", "x": "at", "y": ["records"] },
            "query": { "inline": {
                "sql": format!("SELECT date_bin($3::interval, time_unix_nano, $1::timestamptz) AS at, count(*) AS records FROM bifrost.logs.records WHERE {window} GROUP BY 1 ORDER BY at"),
                "parameters": [{ "binding": "range_start" }, { "binding": "range_end" }, { "binding": "bucket" }] } } } } },
        { "id": "total", "title": "Records in range", "layout": { "x": 0, "y": 0, "w": 6, "h": 6 },
          "chart": stat(format!("SELECT count(*) AS records FROM bifrost.logs.records WHERE {window}")) },
        { "id": "errors", "title": "Errors in range", "layout": { "x": 6, "y": 0, "w": 6, "h": 6 },
          "chart": stat(format!("SELECT count(*) AS records FROM bifrost.logs.records WHERE {window} AND severity_text = 'ERROR'")) },
    ]);
    let dashboard = post(server, &token, &format!("/v1/tenants/{}/analytics/assets", seed.tenant), json!({
        "title": format!("{} board", seed.service),
        "definition": { "kind": "dashboard", "spec": { "default_range": { "last": "1h" }, "panels": panels } },
    })).await;
    let dashboard = dashboard["summary"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no dashboard id in {dashboard}"))
        .to_owned();
    let fixture = json!({
        "key": seed.tenant, "service": seed.service, "verifier": seed.verifier,
        "records": seed.records, "adminKey": admin_key, "prompt": subject, "dashboard": dashboard,
    });
    (tenant, fixture)
}

/// The two heads pull request 7 of `acme/policy` has had, oldest first.
const PULL_HEADS: [&str; 2] = [
    "aaaaaaa000000000000000000000000000000001",
    "bbbbbbb000000000000000000000000000000002",
];

/// Connect `tenant` (route key `slug`) to the GitHub mock's `acme/policy`,
/// declare a Repository binding the queued Verifier `pr-review` to its pull
/// requests, open pull request 7 at the first of [`PULL_HEADS`] and push the
/// second, so the pull request has two review generations: the first's
/// execution superseded, the second's queued.
///
/// # Panics
/// Panics when the connection, declaration or a delivery is refused.
async fn seed_pull_request(
    srv: &WyrdTestServer,
    server: &str,
    mock: &GithubAppMock,
    tenant: wyrd_spec::ids::DataTenantId,
    slug: &str,
    admin_key: &str,
) {
    install(srv, mock, tenant, slug, &format!("{slug}-github-admin")).await;
    let dir = tempfile::tempdir().expect("checkout creates");
    std::fs::write(
        dir.path().join("pr-review.yaml"),
        "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: pr-review\n  version: 1.0.0\nspec:\n  inputs:\n    answer: {type: json}\n  requirements:\n    - id: approves\n      statement: The answer is approve\n      check: {kind: assert, path: inputs.answer, operator: equals, expected: approve}\n",
    )
    .expect("verifier file writes");
    std::fs::write(
        dir.path().join("policy.yaml"),
        format!("apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.0.0\nspec:\n  repository_id: \"{REPOSITORY}\"\n  verified_by:\n    - verifier: ./pr-review.yaml\n      runs_on: {{kind: pull_request}}\n"),
    )
    .expect("policy file writes");
    let input = wyrd_loader::build_declaration_input(
        wyrd_loader::load(&dir.path().join("policy.yaml")).expect("policy loads"),
    )
    .expect("declaration input builds");
    let token = access_token(server, admin_key).await;
    post(
        server,
        &token,
        &format!("/v1/tenants/{slug}/cards"),
        serde_json::to_value(input.to_declare_card_request()).expect("request serializes"),
    )
    .await;
    mock.set_pull_request(
        REPOSITORY,
        7,
        PullRequest::open(
            REPOSITORY,
            "base000000000000000000000000000000000000",
            PULL_HEADS[0],
        ),
    );
    for (action, head) in [("opened", PULL_HEADS[0]), ("synchronize", PULL_HEADS[1])] {
        mock.edit_pull_request(REPOSITORY, 7, |pull| head.clone_into(&mut pull.head_sha));
        let payload = mock.pull_request_event(INSTALLATION, REPOSITORY, 7, action);
        let (status, _) = mock
            .deliver_new(server, "pull_request", &payload)
            .await
            .expect("delivery sends");
        assert_eq!(status.as_u16(), 202, "{action} is accepted");
    }
}

/// Seed a lightweight workspace, human user, and known personal credentials
/// directly on `srv` for the Account SPA journey.
///
/// # Panics
/// Panics if tenant creation, admin bootstrap, user creation, or credential
/// seeding fails.
async fn seed_account_tenant(
    srv: &WyrdTestServer,
    server: &str,
    slug: &str,
    service: &str,
    credential_count: i64,
    revoke_oldest: bool,
    seed_expired_invitation: bool,
) -> Value {
    let tenant = srv.seed_tenant(slug).await.expect("account tenant seeds");
    let admin_key = srv
        .bootstrap_service_in_tenant(tenant, &format!("{slug}-admin"), &["admin"])
        .await
        .expect("account admin bootstraps")
        .api_key()
        .expect("a service has a key")
        .expose_secret()
        .to_owned();
    let token = access_token(server, &admin_key).await;
    let username = format!("{service}-human");
    let created = post(
        server,
        &token,
        &format!("/v1/tenants/{slug}/principals/users"),
        json!({
            "username": username,
            "password": BOARD_HUMAN_PASSWORD,
            "assignments": [{ "role": "viewer", "scope": "all" }],
        }),
    )
    .await;
    let principal_id = created["principal_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no principal_id in {created}"))
        .to_owned();
    let principal_uuid = uuid::Uuid::parse_str(&principal_id).expect("principal uuid");
    let mut conn = srv.tenant_conn_for(tenant).await.expect("tenant conn");
    let mut seeded_ids = Vec::new();
    let mut seeded_names = Vec::new();
    let mut revoked_id = Value::Null;
    for ordinal in 1..=credential_count {
        let name = format!("{service}-key-{ordinal:02}");
        let is_revoked = revoke_oldest && ordinal == 1;
        let id: uuid::Uuid = sqlx::query_scalar(
            r#"
            INSERT INTO wyrd.auth_api_keys (
                id, data_tenant_id, principal_id, user_id, prefix, key_hash,
                sub_principal_id, act_principal_id, name, permission_ceiling,
                created_at, expires_at, revoked_at
            )
            VALUES (
                gen_random_uuid(), $1, $2, $2,
                'wyrd_sk_ui_' || gen_random_uuid(), md5(gen_random_uuid()::text),
                $2, $2, $3, '["cards:read"]',
                statement_timestamp() - make_interval(secs => $4::double precision),
                statement_timestamp() + interval '30 days',
                CASE WHEN $5 THEN statement_timestamp() ELSE NULL END
            )
            RETURNING id
            "#,
        )
        .bind(tenant.as_uuid())
        .bind(principal_uuid)
        .bind(&name)
        .bind((credential_count + 10 - ordinal) as f64)
        .bind(is_revoked)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("seed credential");
        let id_str = id.to_string();
        if is_revoked {
            revoked_id = json!(id_str);
        }
        seeded_ids.push(id_str);
        seeded_names.push(name);
    }
    conn.commit().await.expect("commit seeded credentials");
    // Reverse to match the API's newest-first order (created_at DESC, id DESC).
    seeded_ids.reverse();
    seeded_names.reverse();
    let expired_invitation_code = if seed_expired_invitation {
        let invited = post(
            server,
            &token,
            &format!("/v1/tenants/{slug}/principals/users/invitations"),
            json!({
                "recipients": [format!("expired-{service}@example.test")],
                "assignments": [{ "role": "viewer", "scope": "all" }],
            }),
        )
        .await;
        let invitation_id = uuid::Uuid::parse_str(
            invited["invitations"][0]["invitation"]["id"]
                .as_str()
                .unwrap_or_else(|| panic!("no invitation id in {invited}")),
        )
        .expect("invitation uuid");
        let invitation_link = invited["invitations"][0]["invitation_link"]
            .as_str()
            .unwrap_or_else(|| panic!("no invitation_link in {invited}"));
        let code = invitation_link.split_once("#invitation=").map_or_else(
            || panic!("no #invitation= fragment in {invitation_link}"),
            |(_, code)| code.to_owned(),
        );
        let mut inv_conn = srv.tenant_conn_for(tenant).await.expect("inv tenant conn");
        sqlx::query(
            "UPDATE wyrd.auth_user_invitations \
                SET created_at = created_at - interval '25 hours', \
                    expires_at = expires_at - interval '25 hours' \
              WHERE id = $1",
        )
        .bind(invitation_id)
        .execute(&mut **inv_conn.transaction())
        .await
        .expect("backdate invitation");
        inv_conn.commit().await.expect("commit expired invitation");
        json!(code)
    } else {
        Value::Null
    };
    let expired_reset_code = if seed_expired_invitation {
        let reset_user = post(
            server,
            &token,
            &format!("/v1/tenants/{slug}/principals/users"),
            json!({
                "username": format!("expired-reset-{service}"),
                "password": BOARD_HUMAN_PASSWORD,
                "assignments": [{ "role": "viewer", "scope": "all" }],
            }),
        )
        .await;
        let reset_uid = uuid::Uuid::parse_str(
            reset_user["principal_id"]
                .as_str()
                .unwrap_or_else(|| panic!("no principal_id in {reset_user}")),
        )
        .expect("reset user uuid");
        let issued_reset = post(
            server,
            &token,
            &format!("/v1/tenants/{slug}/principals/users/{reset_uid}/password-reset"),
            json!({}),
        )
        .await;
        let reset_code = issued_reset["reset_code"]
            .as_str()
            .unwrap_or_else(|| panic!("no reset_code in {issued_reset}"))
            .to_owned();
        let mut reset_conn = srv
            .tenant_conn_for(tenant)
            .await
            .expect("reset tenant conn");
        sqlx::query(
            "UPDATE wyrd.auth_password_resets \
                SET created_at = created_at - interval '2 hours', \
                    expires_at = expires_at - interval '2 hours' \
              WHERE user_id = $1",
        )
        .bind(reset_uid)
        .execute(&mut **reset_conn.transaction())
        .await
        .expect("backdate password reset");
        reset_conn.commit().await.expect("commit expired reset");
        json!(reset_code)
    } else {
        Value::Null
    };
    json!({
        "key": slug,
        "service": service,
        "username": username,
        "principalId": principal_id,
        "adminKey": admin_key,
        "seededCredentialCount": credential_count,
        "seededCredentialIds": seeded_ids,
        "seededCredentialNames": seeded_names,
        "revokedCredentialId": revoked_id,
        "expiredInvitationCode": expired_invitation_code,
        "expiredResetCode": expired_reset_code,
    })
}

/// Run one Vitest integration test file against `fixture` and return its exit
/// status so multi-suite journeys complete teardown and execute all selected
/// branches before asserting aggregate success.
///
/// # Panics
/// Panics if Vitest fails to spawn or its blocking join handle panics.
async fn run_board_vitest(
    file: &str,
    fixture: Value,
    filter: Option<&str>,
) -> std::process::ExitStatus {
    let mut vitest = Command::new("pnpm");
    vitest
        .current_dir(ui_dir())
        .args(["exec", "vitest", "run", file])
        .env("WYRD_UI_INTEGRATION", "1")
        .env("WYRD_UI_BOARD", fixture.to_string());
    if let Some(filter) = filter {
        vitest.args(["-t", filter]);
    }
    tokio::task::spawn_blocking(move || vitest.status())
        .await
        .expect("vitest task joins")
        .expect("vitest runs")
}

/// The Verify and Observe board journey and the direct Rust Account SPA journey.
///
/// `board.integration.test.ts` runs through a production BFF and recording proxy
/// at `http://localhost:<proxy>` in front of one bound Wyrd server whose
/// `WYRD_PUBLIC_URL` matches that proxy origin.
///
/// `account.integration.test.ts` navigates directly to its own bound Wyrd
/// server (`http://127.0.0.1:<port>`) with NO Node BFF or proxy, so that
/// server's `WYRD_PUBLIC_URL` equals its own bound listener address.
///
/// # Panics
/// Panics when setup fails or the Vitest journey does not pass.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a built UI; run via `mise run test:board:ui`"]
async fn board_ui_journey() {
    let filter = std::env::var("WYRD_UI_BOARD_FILTER")
        .ok()
        .filter(|f| !f.is_empty());
    let suite = std::env::var("WYRD_UI_BOARD_SUITE")
        .ok()
        .filter(|s| !s.is_empty());
    let account_filter = filter
        .as_deref()
        .is_some_and(|f| f.contains("Workspace shell keeps"));
    let (run_board, run_account) = match suite.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("board") => {
            assert!(
                !account_filter,
                "WYRD_UI_BOARD_SUITE=board conflicts with Account filter {filter:?}"
            );
            (true, false)
        }
        Some("account") => (false, true),
        Some(other) => {
            panic!("unknown WYRD_UI_BOARD_SUITE={other:?}; expected 'board' or 'account'")
        }
        None if account_filter => (false, true),
        None => (true, true),
    };

    let mut failures = Vec::new();

    if run_board {
        let host = format!("localhost:{}", free_port());
        let origin = format!("http://{host}");
        let mock = GithubAppMock::start().expect("the GitHub mock starts");
        mock.add_installation(INSTALLATION, &[(REPOSITORY, "acme/policy")]);
        mock.add_user("octo", &[INSTALLATION]);
        mock.sign_in("octo");
        mock.install_target(INSTALLATION);
        let srv = WyrdTestServerBuilder::default()
            .with_public_url_for_test(&origin)
            .with_github_app_for_test(&mock)
            .start_bound()
            .await
            .expect("server starts");
        let server = srv.base_url().expect("bound server has a URL").to_owned();
        let now_ns = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock is after the epoch")
                .as_nanos(),
        )
        .expect("now fits in i64 nanoseconds");
        let seeds = [
            BoardSeed {
                tenant: "board-a",
                service: "alpha",
                severity: "INFO",
                verifier: "alpha-verifier",
                records: 70,
            },
            BoardSeed {
                tenant: "board-b",
                service: "beta",
                severity: "WARN",
                verifier: "beta-verifier",
                records: 3,
            },
        ];
        let mut tenants = Vec::new();
        for seed in &seeds {
            let (tenant, fixture) = seed_board(&srv, &server, seed, now_ns).await;
            tenants.push((tenant, fixture));
        }
        let (pulled, pulled_fixture) = &tenants[1];
        seed_pull_request(
            &srv,
            &server,
            &mock,
            *pulled,
            seeds[1].tenant,
            pulled_fixture["adminKey"].as_str().expect("admin key"),
        )
        .await;
        let tenants: Vec<Value> = tenants.into_iter().map(|(_, fixture)| fixture).collect();
        srv.flush_bifrost().await.expect("seeded records flush");

        let fixture = json!({
            "origin": origin,
            "server": server,
            "seededAt": now_ns.to_string(),
            "humanPassword": BOARD_HUMAN_PASSWORD,
            "pullHeads": PULL_HEADS,
            "tenants": tenants,
        });
        let board_status = run_board_vitest(
            "app/lib/board.integration.test.ts",
            fixture,
            filter.as_deref(),
        )
        .await;
        srv.shutdown().await.expect("server shuts down");
        if !board_status.success() {
            failures.push(format!("board.integration.test.ts: {board_status}"));
        }
    }

    if run_account {
        const EXPECTED_SOCIAL_PROVIDERS: [&str; 2] = ["google", "github"];
        let require_full_account_env = filter.is_none();
        let mail_env = if require_full_account_env {
            Some((
                std::env::var("WYRD_TEST_MAILPIT_SMTP").expect(
                    "WYRD_TEST_MAILPIT_SMTP is required for full WYRD_UI_BOARD_SUITE=account",
                ),
                std::env::var("WYRD_TEST_MAILPIT_API").expect(
                    "WYRD_TEST_MAILPIT_API is required for full WYRD_UI_BOARD_SUITE=account",
                ),
            ))
        } else {
            match (
                std::env::var("WYRD_TEST_MAILPIT_SMTP"),
                std::env::var("WYRD_TEST_MAILPIT_API"),
            ) {
                (Ok(smtp), Ok(api)) => Some((smtp, api)),
                _ => None,
            }
        };
        let sso_env = if require_full_account_env {
            Some((
                std::env::var("WYRD_KEYCLOAK_ISSUER").expect(
                    "WYRD_KEYCLOAK_ISSUER is required for full WYRD_UI_BOARD_SUITE=account",
                ),
                std::env::var("WYRD_DEX_ISSUER")
                    .expect("WYRD_DEX_ISSUER is required for full WYRD_UI_BOARD_SUITE=account"),
            ))
        } else {
            match (
                std::env::var("WYRD_KEYCLOAK_ISSUER"),
                std::env::var("WYRD_DEX_ISSUER"),
            ) {
                (Ok(kc), Ok(dex)) => Some((kc, dex)),
                _ => None,
            }
        };
        let google_mock = wiremock::MockServer::start().await;
        let github_mock = wiremock::MockServer::start().await;
        let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
        let grpc_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
        let account_origin = format!("http://{http_addr}");
        let gate = wyrd_testing::request_gate::RequestGate::new();
        let (delay_control_url, gate_task) = std::sync::Arc::clone(&gate)
            .spawn_control_server()
            .await
            .expect("delay control server starts");
        let srv = WyrdTestServerBuilder::default()
            .with_bind_addrs_for_test(http_addr, grpc_addr)
            .with_public_url_for_test(&account_origin)
            .with_social_endpoints_for_test(wyrd_server::config::SocialConfig {
                google_issuer: Some(google_mock.uri()),
                github_url: Some(github_mock.uri()),
                github_api_url: Some(github_mock.uri()),
                ..Default::default()
            })
            .with_request_gate_for_test(gate)
            .start_bound()
            .await
            .expect("account server starts");
        let server = srv.base_url().expect("bound server has a URL").to_owned();
        let platform_token = operator_token(&srv, &server).await;
        let tenants = vec![
            seed_account_tenant(&srv, &server, "board-a", "alpha", 55, true, true).await,
            seed_account_tenant(&srv, &server, "board-b", "beta", 1, false, false).await,
        ];
        let mut fixture = json!({
            "origin": account_origin,
            "server": server,
            "humanPassword": BOARD_HUMAN_PASSWORD,
            "platformToken": platform_token,
            "delayControlUrl": delay_control_url,
            "tenants": tenants,
        });
        if let Some((smtp, api)) = mail_env {
            let (host, port) = smtp
                .rsplit_once(':')
                .expect("WYRD_TEST_MAILPIT_SMTP is host:port");
            let port: u16 = port.parse().expect("mailpit SMTP port is u16");
            // Configure Mailpit relay upfront and seed 21 workspaces sharing one verified
            // contact address so discovery continuation recovery exercises real server pagination.
            let mail_http = reqwest::Client::new();
            let mail_cfg = mail_http
                .put(format!("{server}/platform/mail"))
                .header("x-wyrd-access-token", format!("Bearer {platform_token}"))
                .json(&json!({
                    "host": host,
                    "port": port,
                    "tls": "none",
                    "sender": "onboarding@wyrd.test",
                }))
                .send()
                .await
                .expect("configure mail relay");
            assert!(
                mail_cfg.status().is_success(),
                "configure mail relay: {}",
                mail_cfg.status()
            );
            let pager_email = "pager@example.test";
            let pager_slugs: Vec<String> = (0..21).map(|n| format!("disc-{n:02}")).collect();
            for slug in &pager_slugs {
                let created = mail_http
                    .post(format!("{server}/platform/tenants"))
                    .header("x-wyrd-access-token", format!("Bearer {platform_token}"))
                    .json(&json!({
                        "slug": slug,
                        "display_name": format!("Discovery {slug}"),
                        "human_admin": { "username": "admin", "password": BOARD_HUMAN_PASSWORD },
                    }))
                    .send()
                    .await
                    .expect("create discovery pager tenant");
                assert!(
                    created.status().is_success(),
                    "create {slug}: {}",
                    created.status()
                );
            }
            let superuser = srv
                .pg_fixture()
                .superuser_pool()
                .expect("superuser pool opens");
            sqlx::query(
                "INSERT INTO wyrd.auth_user_contacts (data_tenant_id, user_id, address) \
                 SELECT u.data_tenant_id, u.id, $1 \
                   FROM wyrd.auth_users u JOIN platform.tenants t USING (data_tenant_id) \
                  WHERE t.slug LIKE 'disc-%'",
            )
            .bind(pager_email)
            .execute(&superuser)
            .await
            .expect("seed discovery pager contacts");
            let mut synced = 0_i64;
            for _ in 0..100 {
                synced = sqlx::query_scalar("SELECT count(*) FROM platform.workspace_directory")
                    .fetch_one(&superuser)
                    .await
                    .expect("count workspace_directory");
                if synced >= 21 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(
                synced >= 21,
                "expected >=21 synced workspace_directory rows, got {synced}"
            );
            fixture["mail"] = json!({
                "host": host,
                "port": port,
                "api": api,
            });
            fixture["discoveryPager"] = json!({
                "email": pager_email,
                "expectedPage1": &pager_slugs[..20],
                "expectedPage2": &pager_slugs[20..],
            });
        }
        if let Some((kc, dex)) = sso_env {
            let account_host = http_addr.to_string();
            let http = reqwest::Client::new();
            // Configure, test, and enable Google and GitHub via the real
            // platform API so advertised provider order is genuinely non-empty.
            super::platform_admin_e2e::mount_platform_provider(
                &google_mock,
                super::platform_admin_e2e::platform_key_set("google-key"),
                wiremock::ResponseTemplate::new(500),
            )
            .await;
            let google_stored: Value = http
                .put(format!("{server}/platform/social/providers/google"))
                .header("x-wyrd-access-token", format!("Bearer {platform_token}"))
                .json(&json!({ "client_id": "wyrd-google", "client_secret": "google-secret" }))
                .send()
                .await
                .expect("configure google")
                .json()
                .await
                .expect("google config json");
            let google_rev = google_stored["revision"].as_u64().expect("google revision");
            let google_begun: Value = http
                .post(format!("{server}/platform/social/providers/google/test"))
                .header("x-wyrd-access-token", format!("Bearer {platform_token}"))
                .json(&json!({ "expected_revision": google_rev }))
                .send()
                .await
                .expect("begin google test")
                .json()
                .await
                .expect("google test json");
            let google_query = super::platform_admin_e2e::authorization_query(
                google_begun["authorization_url"]
                    .as_str()
                    .expect("google authorization_url"),
            );
            super::platform_admin_e2e::mount_platform_provider(
                &google_mock,
                super::platform_admin_e2e::platform_key_set("google-key"),
                super::platform_admin_e2e::platform_token_reply(
                    &google_mock.uri(),
                    &google_query["nonce"],
                    "wyrd-google",
                    "google-key",
                ),
            )
            .await;
            let google_cb = http
                .get(format!(
                    "{server}{}",
                    super::platform_admin_e2e::social_callback(
                        &google_query["state"],
                        &google_mock.uri()
                    )
                ))
                .send()
                .await
                .expect("google test callback");
            assert!(
                google_cb.status().is_success(),
                "google cb: {}",
                google_cb.status()
            );
            let google_enabled = http
                .put(format!("{server}/platform/social/providers/google/enabled"))
                .header("x-wyrd-access-token", format!("Bearer {platform_token}"))
                .json(&json!({ "enabled": true, "expected_revision": google_rev }))
                .send()
                .await
                .expect("enable google");
            assert!(
                google_enabled.status().is_success(),
                "enable google: {}",
                google_enabled.status()
            );

            let github_stored: Value = http
                .put(format!("{server}/platform/social/providers/github"))
                .header("x-wyrd-access-token", format!("Bearer {platform_token}"))
                .json(&json!({ "client_id": "wyrd-github", "client_secret": "github-secret" }))
                .send()
                .await
                .expect("configure github")
                .json()
                .await
                .expect("github config json");
            let github_rev = github_stored["revision"].as_u64().expect("github revision");
            let github_begun: Value = http
                .post(format!("{server}/platform/social/providers/github/test"))
                .header("x-wyrd-access-token", format!("Bearer {platform_token}"))
                .json(&json!({ "expected_revision": github_rev }))
                .send()
                .await
                .expect("begin github test")
                .json()
                .await
                .expect("github test json");
            let github_query = super::platform_admin_e2e::authorization_query(
                github_begun["authorization_url"]
                    .as_str()
                    .expect("github authorization_url"),
            );
            super::platform_admin_e2e::mount_github(
                &github_mock,
                "gho_operator",
                json!({ "id": 1, "login": "operator" }),
            )
            .await;
            let github_cb = http
                .get(format!(
                    "{server}{}",
                    super::platform_admin_e2e::github_callback(&github_query["state"])
                ))
                .send()
                .await
                .expect("github test callback");
            assert!(
                github_cb.status().is_success(),
                "github cb: {}",
                github_cb.status()
            );
            let github_enabled = http
                .put(format!("{server}/platform/social/providers/github/enabled"))
                .header("x-wyrd-access-token", format!("Bearer {platform_token}"))
                .json(&json!({ "enabled": true, "expected_revision": github_rev }))
                .send()
                .await
                .expect("enable github");
            assert!(
                github_enabled.status().is_success(),
                "enable github: {}",
                github_enabled.status()
            );

            let sso_owner_key = sso_tenant(
                &srv,
                &server,
                &account_host,
                "board-sso",
                keycloak_connection(),
                KEYCLOAK_ALICE,
            )
            .await;
            let sso_methods_resp = http
                .get(format!("{server}/auth/browser/methods?tenant=board-sso"))
                .send()
                .await
                .expect("sso methods respond");
            assert_eq!(
                sso_methods_resp.status(),
                reqwest::StatusCode::OK,
                "mixed-SSO methods must return HTTP 200"
            );
            let sso_methods: Value = sso_methods_resp.json().await.expect("sso methods json");
            assert_eq!(sso_methods["company_sso"], true, "{sso_methods}");
            assert_eq!(sso_methods["password"], true, "{sso_methods}");
            assert_eq!(
                sso_methods["providers"],
                json!(EXPECTED_SOCIAL_PROVIDERS),
                "advertised providers must match independent server configuration: {sso_methods}"
            );
            fixture["ssoTenant"] = json!({
                "key": "board-sso",
                "adminKey": sso_owner_key,
                "provider": "keycloak",
                "username": KEYCLOAK_ALICE.0,
                "password": KEYCLOAK_ALICE.1,
                "expectedProviders": EXPECTED_SOCIAL_PROVIDERS,
                "expectedMethods": sso_methods,
            });

            // Dedicated mandatory SSO tenant: activate Keycloak, complete a
            // real browser company sign-in as KEYCLOAK_ALICE, and enable
            // `require_company_sso` via the real login-policy endpoint.
            let mandatory_owner_key = sso_tenant(
                &srv,
                &server,
                &account_host,
                "board-sso-only",
                keycloak_connection(),
                KEYCLOAK_ALICE,
            )
            .await;
            let mandatory_bearer = access_token(&server, &mandatory_owner_key).await;
            let policy_client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("policy client");
            let current_policy: Value = policy_client
                .get(format!(
                    "{server}/v1/tenants/board-sso-only/identity/login-policy"
                ))
                .header("x-wyrd-access-token", format!("Bearer {mandatory_bearer}"))
                .send()
                .await
                .expect("read login policy")
                .json()
                .await
                .expect("login policy json");
            let begin = policy_client
                .post(format!("{server}/auth/browser/login"))
                .header("origin", &account_origin)
                .json(&json!({ "tenant": "board-sso-only" }))
                .send()
                .await
                .expect("begin company login");
            assert!(begin.status().is_success(), "begin: {}", begin.status());
            let login_cookie = begin
                .headers()
                .get_all(reqwest::header::SET_COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .find_map(|v| v.split(';').next().filter(|p| p.starts_with("wyrd_login=")))
                .expect("wyrd_login cookie")
                .to_owned();
            let begin_body: Value = begin.json().await.expect("begin json");
            let auth_url: reqwest::Url = begin_body["authorization_url"]
                .as_str()
                .expect("authorization_url")
                .parse()
                .expect("auth url parses");
            let (_, callback_uri) = auth_url
                .query_pairs()
                .find(|(k, _)| k == "redirect_uri")
                .expect("redirect_uri");
            let returned =
                provider_sign_in(&auth_url, KEYCLOAK_ALICE.0, KEYCLOAK_ALICE.1, &callback_uri)
                    .await;
            let callback_resp = policy_client
                .get(format!(
                    "{server}/auth/callback?{}",
                    returned.query().unwrap_or_default()
                ))
                .header("cookie", &login_cookie)
                .send()
                .await
                .expect("callback responds");
            assert_eq!(
                callback_resp.status(),
                reqwest::StatusCode::SEE_OTHER,
                "callback status: {}",
                callback_resp.status()
            );
            let session_cookie = wyrd_testing::human_login::tenant_session_cookie(
                callback_resp.headers(),
                "board-sso-only",
            )
            .expect("board-sso-only session cookie");
            let policy_resp = policy_client
                .put(format!(
                    "{server}/v1/tenants/board-sso-only/identity/login-policy"
                ))
                .header("origin", &account_origin)
                .header("cookie", &session_cookie)
                .json(&json!({
                    "require_company_sso": true,
                    "expected_revision": current_policy["revision"],
                    "expected_connection": current_policy["connection"],
                }))
                .send()
                .await
                .expect("enable mandatory sso");
            assert_eq!(
                policy_resp.status(),
                reqwest::StatusCode::OK,
                "enable mandatory sso: {}",
                policy_resp.text().await.unwrap_or_default()
            );
            let mandatory_methods_resp = policy_client
                .get(format!(
                    "{server}/auth/browser/methods?tenant=board-sso-only"
                ))
                .send()
                .await
                .expect("mandatory methods");
            assert_eq!(
                mandatory_methods_resp.status(),
                reqwest::StatusCode::OK,
                "mandatory-SSO methods must return HTTP 200"
            );
            let mandatory_methods: Value = mandatory_methods_resp
                .json()
                .await
                .expect("mandatory methods json");
            assert_eq!(
                mandatory_methods["company_sso"], true,
                "{mandatory_methods}"
            );
            assert_eq!(mandatory_methods["password"], false, "{mandatory_methods}");
            fixture["mandatorySsoTenant"] = json!({
                "key": "board-sso-only",
                "adminKey": mandatory_owner_key,
                "provider": "keycloak",
                "username": KEYCLOAK_ALICE.0,
                "password": KEYCLOAK_ALICE.1,
                "expectedMethods": mandatory_methods,
            });
            fixture["providers"] = json!({
                "keycloakIssuer": kc,
                "dexIssuer": dex,
                "keycloak": {
                    "issuer": kc,
                    "clientId": "wyrd-human",
                    "username": KEYCLOAK_ALICE.0,
                    "password": KEYCLOAK_ALICE.1,
                },
                "dex": {
                    "issuer": dex,
                    "clientId": "wyrd-human",
                    "username": DEX_ALICE.0,
                    "password": DEX_ALICE.1,
                },
            });
        }
        let account_status = run_board_vitest(
            "app/lib/account.integration.test.ts",
            fixture,
            filter.as_deref(),
        )
        .await;
        gate_task.abort();
        srv.shutdown().await.expect("account server shuts down");
        if !account_status.success() {
            failures.push(format!("account.integration.test.ts: {account_status}"));
        }
    }

    assert!(
        failures.is_empty(),
        "UI journeys failed: {}",
        failures.join(", ")
    );
}

/// The production onboarding UI journey: a real Chromium at the public
/// origin of a production BFF in front of one bound Wyrd server, with the
/// repository Mailpit as the deployment's mail relay, and the journey's own
/// fake Google and fake Turnstile Siteverify as the deployment's provider
/// endpoints.
///
/// The Vitest journey `app/lib/server/auth/onboarding.integration.test.ts`
/// configures the relay and signup through the platform API with the
/// operator token, then drives the root, signup, email-proof, workspace,
/// discovery, recovery-contact and reset pages, and Google and challenged
/// workspace signup, as a visitor would, reading
/// each mailed link or code from Mailpit. Rust owns every proof, cookie and
/// session; the pages only render and call the browser's `/auth/*` leg.
///
/// # Panics
/// Panics when setup fails, Mailpit is not provisioned, or the Vitest
/// journey does not pass.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Mailpit and a built UI; run via `mise run test:identity:ui`"]
async fn onboarding_ui_journey() {
    let smtp = std::env::var("WYRD_TEST_MAILPIT_SMTP")
        .expect("WYRD_TEST_MAILPIT_SMTP is set by scripts/postgres/with-test-postgres.sh");
    let mail_api = std::env::var("WYRD_TEST_MAILPIT_API").expect("WYRD_TEST_MAILPIT_API is set");
    let (smtp_host, smtp_port) = smtp.rsplit_once(':').expect("Mailpit SMTP is host:port");
    let host = format!("localhost:{}", free_port());
    let origin = format!("http://{host}");
    // The journeys serve a fake Google and a fake Siteverify on these ports.
    let google = format!("http://127.0.0.1:{}", free_port());
    let siteverify = format!("http://127.0.0.1:{}/siteverify", free_port());
    let srv = WyrdTestServerBuilder::default()
        .with_public_url_for_test(&origin)
        .with_social_endpoints_for_test(wyrd_server::config::SocialConfig {
            google_issuer: Some(google.clone()),
            turnstile_siteverify_url: Some(siteverify.clone()),
            ..Default::default()
        })
        .start_bound()
        .await
        .expect("server starts");
    let server = srv.base_url().expect("bound server has a URL").to_owned();
    let operator = operator_token(&srv, &server).await;
    let bff = start_bff(&server, &origin, None, &[]).await;
    let fixture = json!({
        "origin": origin,
        "bff": bff.url,
        "server": server,
        "operator": operator,
        "google": google,
        "siteverify": siteverify,
        "mail": {
            "host": smtp_host,
            "port": smtp_port.parse::<u16>().expect("Mailpit SMTP port"),
            "api": mail_api,
        },
    });
    let mut vitest = Command::new("pnpm");
    vitest
        .current_dir(ui_dir())
        .args([
            "exec",
            "vitest",
            "run",
            "app/lib/server/auth/onboarding.integration.test.ts",
        ])
        .env("WYRD_UI_INTEGRATION", "1")
        .env("WYRD_UI_ONBOARDING", fixture.to_string());
    if let Ok(filter) = std::env::var("WYRD_UI_FILTER") {
        vitest.args(["-t", &filter]);
    }
    let status = tokio::task::spawn_blocking(move || vitest.status())
        .await
        .expect("vitest task joins")
        .expect("vitest runs");
    drop(bff);
    srv.shutdown().await.expect("server shuts down");
    assert!(
        status.success(),
        "the onboarding UI journey failed: {status}"
    );
}

/// One answer a [`NginxBrowser`] observed, redirects unfollowed.
struct Visit {
    /// The response status.
    status: reqwest::StatusCode,
    /// The `Location` header, when one was sent.
    location: Option<String>,
    /// Every raw `Set-Cookie` header.
    set_cookies: Vec<String>,
    /// Whether React Router answered it as route data (`X-Remix-Response`).
    router_data: bool,
    /// The response body as text.
    body: String,
}

/// A browser at the official image's nginx public origin: a host-only cookie
/// jar that follows no redirect, so every `Set-Cookie` and `Location` nginx
/// returns is observed. Cookies are sent to every path, as the jar ignores
/// cookie paths: the deployment itself must select what each owner reads.
struct NginxBrowser {
    /// Redirect-free HTTP client.
    client: reqwest::Client,
    /// The public origin every request goes to.
    origin: String,
    /// Live cookies by name.
    cookies: std::collections::BTreeMap<String, String>,
}

impl NginxBrowser {
    /// A browser with an empty jar at `origin`.
    ///
    /// # Panics
    /// Panics when the HTTP client cannot be built.
    fn new(origin: &str) -> Self {
        Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("client builds"),
            origin: origin.to_owned(),
            cookies: std::collections::BTreeMap::new(),
        }
    }

    /// Visit `path` on the public origin: a `GET`, or with `form` a form
    /// `POST` sent from `origin` (the page's own origin unless given). Applies
    /// every returned cookie to the jar, deleting `Max-Age=0` ones.
    ///
    /// # Panics
    /// Panics when the request fails.
    async fn go(
        &mut self,
        path: &str,
        form: Option<&[(&str, &str)]>,
        origin: Option<&str>,
    ) -> Visit {
        let url = format!("{}{path}", self.origin);
        let mut request = match form {
            Some(fields) => self
                .client
                .post(&url)
                .header("origin", origin.unwrap_or(&self.origin))
                .form(fields),
            None => self.client.get(&url),
        }
        .header("accept", "text/html");
        if !self.cookies.is_empty() {
            let jar = self
                .cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; ");
            request = request.header("cookie", jar);
        }
        let response = request.send().await.expect("nginx answers");
        let status = response.status();
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let set_cookies: Vec<String> = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_owned)
            .collect();
        for raw in &set_cookies {
            let pair = raw.split(';').next().unwrap_or_default();
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            if value.is_empty() || raw.to_ascii_lowercase().contains("max-age=0") {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_owned(), value.to_owned());
            }
        }
        let router_data = response.headers().contains_key("x-remix-response");
        let body = response.text().await.unwrap_or_default();
        Visit {
            status,
            location,
            set_cookies,
            router_data,
            body,
        }
    }
}

/// Run `docker restart` on one container.
///
/// # Panics
/// Panics when Docker refuses.
fn docker_restart(container: &str) {
    let status = Command::new("docker")
        .args(["restart", container])
        .stdout(Stdio::null())
        .status()
        .expect("docker runs");
    assert!(status.success(), "docker restart {container}: {status}");
}

/// The public origin nginx is published on after a restart, which may move
/// the ephemeral host port, once it is ready again.
///
/// # Panics
/// Panics when the port cannot be read or nginx never becomes ready.
async fn published_origin(app: &str) -> String {
    let output = Command::new("docker")
        .args(["port", app, "8080/tcp"])
        .output()
        .expect("docker runs");
    let published = String::from_utf8_lossy(&output.stdout);
    let origin = format!(
        "http://{}",
        published.lines().next().expect("nginx is published").trim()
    );
    let client = reqwest::Client::new();
    for _ in 0..180 {
        if client
            .get(format!("{origin}/readyz"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            return origin;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("the restarted app never became ready at {origin}");
}

/// Real provider sign-in through the official Debian image's nginx public
/// origin, where nginx sends `/auth/*` and `/v1` straight to Rust and every
/// page to the BFF.
///
/// `scripts/server/test-startup-identity.sh` builds the image, serves tenant
/// `acme`, and hands this journey the origin and setup credential in
/// `WYRD_UI_JOURNEY`. The journey activates a Keycloak connection with
/// the credential, then as a browser begins SSO on the sign-in page, signs in
/// at Keycloak, completes Wyrd's callback, uses the session on pages and
/// directly on `/v1`, is refused a replayed callback and foreign-origin
/// mutations, signs in to the platform console and navigates it through its
/// route data, keeps the session across a container restart, and logs out.
///
/// # Panics
/// Panics when the fixture is missing or any step fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the official image; run via `mise run test:identity:ui:container`"]
async fn production_ui_nginx_journey() {
    let fixture: Value = serde_json::from_str(
        &std::env::var("WYRD_UI_JOURNEY").expect("run via `mise run test:identity:ui:container`"),
    )
    .expect("the fixture is JSON");
    let field = |name: &str| {
        fixture[name]
            .as_str()
            .unwrap_or_else(|| panic!("fixture names {name}"))
            .to_owned()
    };
    let (origin, admin_key, app, forwarder) = (
        field("origin"),
        field("admin_key"),
        field("app"),
        field("forwarder"),
    );
    let host = origin.trim_start_matches("http://").to_owned();
    activate_connection(
        &origin,
        &host,
        "acme",
        &admin_key,
        keycloak_connection(),
        KEYCLOAK_ALICE,
    )
    .await;

    // Sign-in begins at the BFF's page, which sets Rust's login binding for the callback alone.
    let mut browser = NginxBrowser::new(&origin);
    let home = browser.go("/t/acme", None, None).await;
    assert_eq!(home.location.as_deref(), Some("/t/acme/login"));
    let page = browser.go("/t/acme/login", None, None).await;
    assert!(
        page.body.contains("Sign in with SSO"),
        "the sign-in page renders"
    );
    let begun = browser
        .go("/t/acme/login", Some(&[("intent", "sso")]), None)
        .await;
    assert_eq!(
        begun.status,
        reqwest::StatusCode::SEE_OTHER,
        "{}",
        begun.body
    );
    let authorization: reqwest::Url = begun
        .location
        .as_deref()
        .expect("sign-in redirects to the provider")
        .parse()
        .expect("provider URL parses");
    assert!(authorization.as_str().starts_with(&keycloak_issuer()));
    assert!(
        begun
            .set_cookies
            .iter()
            .any(|raw| raw.starts_with("wyrd_login=") && raw.contains("Path=/auth/callback")),
        "the login binding is scoped to the callback: {:?}",
        begun.set_cookies
    );

    // Keycloak returns to Wyrd's callback on nginx's origin, which signs the browser in.
    let callback = format!("{origin}/auth/callback");
    let returned = provider_sign_in(
        &authorization,
        KEYCLOAK_ALICE.0,
        KEYCLOAK_ALICE.1,
        &callback,
    )
    .await;
    let completion = format!("/auth/callback?{}", returned.query().unwrap_or_default());
    let signed_in = browser.go(&completion, None, None).await;
    assert_eq!(
        signed_in.status,
        reqwest::StatusCode::SEE_OTHER,
        "{}",
        signed_in.body
    );
    assert_eq!(signed_in.location.as_deref(), Some("/t/acme"));
    assert!(!browser.cookies.contains_key("wyrd_login"));
    let session = browser
        .cookies
        .get("wyrd_session_acme")
        .expect("the tenant session is set")
        .clone();

    // The callback is one-use.
    let replay = browser.go(&completion, None, None).await;
    assert_eq!(replay.status, reqwest::StatusCode::BAD_REQUEST);
    assert!(
        replay.body.contains("WYRD_AUTH_400_INVALID_STATE"),
        "{}",
        replay.body
    );
    assert!(replay.set_cookies.is_empty());

    // The session serves pages through the BFF and `/v1` directly at Rust.
    let settings = browser.go("/t/acme/settings", None, None).await;
    assert_eq!(settings.status, reqwest::StatusCode::OK);
    assert!(
        !settings.body.contains(&session),
        "page data never carries the session"
    );
    let connections = browser
        .go(
            "/v1/tenants/test-tenant-1/identity/oidc/connections",
            None,
            None,
        )
        .await;
    assert_eq!(
        connections.status,
        reqwest::StatusCode::OK,
        "{}",
        connections.body
    );
    assert!(connections.body.contains(&keycloak_issuer()));

    // Foreign-origin mutations are refused at both owners.
    let evil = Some("http://evil.test");
    let refused = browser
        .go(
            "/v1/tenants/test-tenant-1/identity/oidc/candidate/test",
            Some(&[]),
            evil,
        )
        .await;
    assert_eq!(refused.status, reqwest::StatusCode::FORBIDDEN);
    assert!(
        refused.body.contains("WYRD_AUTH_403_ORIGIN_REFUSED"),
        "{}",
        refused.body
    );
    // React Router refuses a cross-site page post before any action runs.
    let csrf = browser
        .go(
            "/t/acme/settings/sign-in",
            Some(&[("intent", "deactivate")]),
            evil,
        )
        .await;
    assert_eq!(
        csrf.status,
        reqwest::StatusCode::BAD_REQUEST,
        "{}",
        csrf.body
    );
    let kept = browser
        .go(
            "/v1/tenants/test-tenant-1/identity/oidc/connections",
            None,
            None,
        )
        .await;
    assert_eq!(
        kept.body, connections.body,
        "the refused post changed nothing"
    );

    // The platform console signs in on its page and navigates by its data route.
    let mut console = NginxBrowser::new(&origin);
    let entered = console
        .go(
            "/platform",
            Some(&[("username", "acme-admin"), ("password", "acme-admin-local")]),
            None,
        )
        .await;
    assert_eq!(
        entered.location.as_deref(),
        Some("/platform/ui"),
        "{}",
        entered.body
    );
    let console_session = console
        .cookies
        .get("wyrd_platform_session")
        .expect("the console session is set")
        .clone();
    // nginx's exact console data locations reach the BFF, not the Rust `/platform` API.
    for path in ["/platform.data", "/platform/ui.data"] {
        let entry = console.go(path, None, None).await;
        assert!(
            entry.router_data,
            "{path} answered from the server: {}",
            entry.body
        );
        assert!(
            entry.status.is_success(),
            "{path}: {} {}",
            entry.status,
            entry.body
        );
    }
    let navigated = console.go("/platform/ui/workspaces.data", None, None).await;
    assert!(navigated.router_data, "{}", navigated.body);
    assert_eq!(
        navigated.status,
        reqwest::StatusCode::OK,
        "{}",
        navigated.body
    );
    assert!(navigated.body.contains("acme"), "{}", navigated.body);
    assert!(
        !navigated.body.contains(&console_session),
        "route data never carries the console session"
    );
    let unsigned = NginxBrowser::new(&origin)
        .go("/platform/ui/workspaces.data", None, None)
        .await;
    assert!(
        !unsigned.body.contains("acme"),
        "route data needs a console session: {}",
        unsigned.body
    );

    // The session outlives a restart of the whole container: Rust keeps it in Postgres.
    // The forwarder shares the app's network namespace, so it restarts after it.
    docker_restart(&app);
    docker_restart(&forwarder);
    browser.origin = published_origin(&app).await;
    let restarted = browser.go("/t/acme/settings", None, None).await;
    assert_eq!(
        restarted.status,
        reqwest::StatusCode::OK,
        "{}",
        restarted.body
    );

    // Logout revokes this session at once and clears its cookie.
    let logout = browser
        .go(
            "/t/acme/settings/account",
            Some(&[("intent", "logout")]),
            None,
        )
        .await;
    assert_eq!(logout.location.as_deref(), Some("/t/acme/login"));
    assert!(!browser.cookies.contains_key("wyrd_session_acme"));
    browser
        .cookies
        .insert("wyrd_session_acme".to_owned(), session);
    let ended = browser.go("/t/acme", None, None).await;
    assert_eq!(ended.location.as_deref(), Some("/t/acme/login"));
    assert!(!browser.cookies.contains_key("wyrd_session_acme"));
}
