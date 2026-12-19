//! Real-server CLI journey for principal administration.
//!
//! The revocation defect this covers — the command authenticated on a header no
//! Wyrd route reads — survived because nothing drove the CLI's transport against
//! a live server. So this journey runs the shipped `wyrd` binary over real HTTP:
//! a principal works, an administrator revokes it through the CLI, and the same
//! principal stops working.

use std::process::{Command, Output};

use assert_cmd::prelude::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use wyrd_testing::principal::within_propagation;
use wyrd_testing::{Bootstrap, WyrdTestServer};

/// Run the shipped CLI with one named credential and a scrubbed ambient
/// environment.
///
/// The credential travels in its environment variable rather than on the command
/// line so nothing lands in the process table.
pub(crate) fn run_cli_with_credential(
    arguments: &[&str],
    variable: &str,
    credential: &str,
) -> Output {
    run_cli_with_env(arguments, &[(variable, credential)])
}

/// Run the shipped CLI with only the named environment sources set.
///
/// Every `WYRD_*` secret source and an ambient `RUST_LOG` are cleared first,
/// so a journey proves the command works from the sources it was given and
/// cannot pass by picking up a developer's ambient login, nor have a CI log
/// filter write a JSON-mode diagnostic log into its config directory.
///
/// # Panics
/// Panics when the `wyrd` binary cannot be built or located, or the process
/// fails to spawn.
pub(crate) fn run_cli_with_env(arguments: &[&str], sources: &[(&str, &str)]) -> Output {
    let mut command = Command::cargo_bin("wyrd").expect("wyrd binary builds");
    command.args(arguments);
    run_scrubbed(command, sources)
}

/// Run `command`, which reaches the shipped CLI, with the ambient environment
/// scrubbed exactly as [`run_cli_with_env`] scrubs it and only `sources` set.
///
/// # Panics
/// Panics when the process fails to spawn.
pub(crate) fn run_scrubbed(mut command: Command, sources: &[(&str, &str)]) -> Output {
    command
        .env(
            "WYRD_CONFIG_HOME",
            std::env::temp_dir().join(format!("wyrd-cli-empty-config-{}", std::process::id())),
        )
        .env_remove("WYRD_ACCESS_TOKEN")
        .env_remove("WYRD_WORKLOAD_TOKEN")
        .env_remove("WYRD_TENANT")
        .env_remove("WYRD_API_KEY")
        .env_remove("WYRD_PLATFORM_CREDENTIAL")
        .env_remove("WYRD_REFRESH_TOKEN")
        .env_remove("WYRD_ISSUER_CLIENT_SECRET")
        .env_remove("RUST_LOG")
        .envs(sources.iter().copied());
    command.output().expect("wyrd command runs")
}

/// Run the CLI off the async runtime, which a subprocess call would otherwise
/// block.
pub(crate) async fn run_cli_async_with_credential(
    arguments: Vec<String>,
    variable: &'static str,
    credential: String,
) -> Output {
    tokio::task::spawn_blocking(move || {
        let arguments = arguments.iter().map(String::as_str).collect::<Vec<_>>();
        run_cli_with_credential(&arguments, variable, &credential)
    })
    .await
    .expect("CLI subprocess joins")
}

/// Run the CLI off the async runtime with an access token.
async fn run_cli_async(arguments: Vec<String>, token: String) -> Output {
    run_cli_async_with_credential(arguments, "WYRD_ACCESS_TOKEN", token).await
}

/// Start a test server behind a real loopback listener.
///
/// The CLI is a separate process, so an in-process router is not reachable: the
/// journey needs a socket. Returns the server for bootstrapping and in-process
/// probes, its base URL for the CLI, and the handles that stop it.
pub(crate) async fn start_served(
    server_name: &str,
) -> (WyrdTestServer, String, CancellationToken, JoinHandle<()>) {
    let socket = std::net::TcpListener::bind("127.0.0.1:0").expect("journey listener binds");
    socket
        .set_nonblocking(true)
        .expect("journey listener becomes nonblocking");
    let address = socket
        .local_addr()
        .expect("journey listener has an address");
    let base_url = format!("http://{address}");
    let server = WyrdTestServer::start_in_process()
        .await
        .unwrap_or_else(|error| panic!("{server_name} test server starts: {error}"));
    let router = wyrd_server::build_router(server.state().clone());
    let listener =
        tokio::net::TcpListener::from_std(socket).expect("journey listener converts to Tokio");
    let shutdown = CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    let serve_handle = tokio::spawn(async move {
        let _ = wyrd_server::app::serve::serve(router, listener, serve_shutdown).await;
    });
    (server, base_url, shutdown, serve_handle)
}

/// Stop the served router and the test server behind it.
pub(crate) async fn stop_served(
    server: WyrdTestServer,
    shutdown: CancellationToken,
    serve_handle: JoinHandle<()>,
) {
    shutdown.cancel();
    serve_handle.await.expect("journey server joins");
    server.shutdown().await.expect("test server shuts down");
}

/// Probe whether one token still reaches an authenticated `/v1` route.
///
/// Uses the in-process router rather than the CLI, so the assertion is about the
/// token's standing and not about a second command's behavior. The token's own
/// workspace is read from `GET /auth/tenant` first, as a client holding only a
/// token does; a refusal there is the probe's answer.
///
/// # Panics
/// Panics when a request cannot be built or answered, or a successful
/// discovery body does not name a tenant.
pub(crate) async fn v1_status(server: &WyrdTestServer, token: &str) -> StatusCode {
    let send = |uri: String| {
        server.oneshot_authenticated(
            token,
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .expect("probe request builds"),
        )
    };
    let discovered = send("/auth/tenant".to_owned())
        .await
        .expect("discovery call completes");
    if !discovered.status().is_success() {
        return discovered.status();
    }
    let body = axum::body::to_bytes(discovered.into_body(), 1 << 16)
        .await
        .expect("discovery body reads");
    let route: serde_json::Value = serde_json::from_slice(&body).expect("discovery is JSON");
    let tenant = route["tenant"]
        .as_str()
        .expect("discovery names the tenant");
    send(format!("/v1/tenants/{tenant}/cards"))
        .await
        .expect("probe call completes")
        .status()
}

/// Exchange a bootstrapped machine principal's API key for an access token.
pub(crate) async fn machine_token(server: &WyrdTestServer, bootstrap: &Bootstrap) -> String {
    let key = bootstrap
        .api_key()
        .expect("machine principal has an api key");
    server
        .exchange_api_key(key)
        .await
        .expect("api key exchange succeeds")
}

/// An administrator revokes a principal through the CLI, against a real server.
///
/// Revocation suspends the principal: its API key can no longer mint a token,
/// and the token it already holds spends current authority, so it is refused
/// once the change propagates, within the five-second bound. The
/// pre-revocation probe proves the CLI really authenticated, so both refusals
/// are the revocation's doing.
#[tokio::test]
async fn principal_revoke_cli_journey() {
    let (server, base_url, shutdown, serve_handle) = start_served("principal revoke").await;
    let admin = server
        .bootstrap_service("cli-revoke-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let admin_token = machine_token(&server, &admin).await;
    let target = server
        .bootstrap_service("cli-revoke-target", &["viewer"])
        .await
        .expect("target bootstraps");
    let target_token = machine_token(&server, &target).await;

    assert_eq!(
        v1_status(&server, &target_token).await,
        StatusCode::OK,
        "the target principal's token works before revocation"
    );

    let revoke = run_cli_async(
        vec![
            "principal".to_owned(),
            "revoke".to_owned(),
            target.id().to_string(),
            "--kind".to_owned(),
            "service".to_owned(),
            "--reason".to_owned(),
            "cli journey".to_owned(),
            "--server".to_owned(),
            base_url.clone(),
        ],
        admin_token.clone(),
    )
    .await;
    assert!(
        revoke.status.success(),
        "revoke command failed: stdout={} stderr={}",
        String::from_utf8_lossy(&revoke.stdout),
        String::from_utf8_lossy(&revoke.stderr)
    );

    assert!(
        server
            .exchange_api_key(target.api_key().expect("target has an api key"))
            .await
            .is_err(),
        "the revoked principal cannot mint another token"
    );
    assert_eq!(
        within_propagation(&StatusCode::UNAUTHORIZED, || v1_status(
            &server,
            &target_token
        ))
        .await,
        StatusCode::UNAUTHORIZED,
        "a token minted before revocation is refused within the propagation bound"
    );

    stop_served(server, shutdown, serve_handle).await;
}

/// A principal without administrative permission cannot revoke through the CLI.
///
/// The refusal must be the server's stable authorization error, not a local
/// guess: a CLI that decided this itself would be a second, driftable policy.
#[tokio::test]
async fn principal_revoke_cli_journey_refuses_an_unprivileged_caller() {
    let (server, base_url, shutdown, serve_handle) = start_served("principal revoke denial").await;
    let caller = server
        .bootstrap_service("cli-revoke-unprivileged", &["viewer"])
        .await
        .expect("unprivileged caller bootstraps");
    let caller_token = machine_token(&server, &caller).await;
    let target = server
        .bootstrap_service("cli-revoke-denied-target", &["viewer"])
        .await
        .expect("target bootstraps");
    let target_token = machine_token(&server, &target).await;

    let revoke = run_cli_async(
        vec![
            "principal".to_owned(),
            "revoke".to_owned(),
            target.id().to_string(),
            "--kind".to_owned(),
            "service".to_owned(),
            "--reason".to_owned(),
            "not allowed".to_owned(),
            "--server".to_owned(),
            base_url.clone(),
        ],
        caller_token,
    )
    .await;
    assert!(
        !revoke.status.success(),
        "an unprivileged caller must not revoke"
    );
    let stderr = String::from_utf8_lossy(&revoke.stderr);
    assert!(
        stderr.contains("WYRD_PERMISSION_403_DENIED_RBAC"),
        "the CLI reports the server's stable authorization error: {stderr}"
    );

    assert_eq!(
        v1_status(&server, &target_token).await,
        StatusCode::OK,
        "the refused revocation left the target principal working"
    );

    stop_served(server, shutdown, serve_handle).await;
}

/// An operator manages stable Service accounts and their workload context
/// entirely through the CLI, against a real server.
///
/// Family association decides which workloads an account may speak for, so it
/// needs tenant administration rather than `service_accounts:write`, and one
/// family has at most one live account. The journey drives every surface that
/// carries the restriction — create, set, list, and workload binding — and
/// proves each refusal is the server's stable error rather than a local guess.
///
/// # Panics
/// Panics when the server, a bootstrap, or the issuer seed fails, or a command
/// succeeds or fails, or prints, contrary to the contract.
#[tokio::test]
async fn stable_account_context_cli_journey() {
    const ISSUER: &str = "https://cli-family.issuer.test";
    let (server, base_url, shutdown, serve_handle) = start_served("stable account context").await;
    let admin = server
        .bootstrap_service("cli-family-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let admin_token = machine_token(&server, &admin).await;
    server
        .seed_role(
            "credential_admin",
            &["service_accounts:write"
                .parse::<wyrd_runtime::Permission>()
                .expect("permission parses")],
        )
        .await
        .expect("role seeds");
    let credentials = server
        .bootstrap_service("cli-family-credentials", &["credential_admin"])
        .await
        .expect("credential admin bootstraps");
    let credentials_token = machine_token(&server, &credentials).await;
    let user = server
        .bootstrap_user("cli-family-user", &["viewer"])
        .await
        .expect("user bootstraps");
    let run = |arguments: &[&str], token: &str| {
        let mut arguments: Vec<String> = arguments.iter().map(|&arg| arg.to_owned()).collect();
        arguments.extend(["--server".to_owned(), base_url.clone()]);
        run_cli_async(arguments, token.to_owned())
    };
    let succeeded = |output: &Output| {
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "command failed: stdout={stdout} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    };
    let refused = |output: &Output, code: &str| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "command must fail with {code}");
        assert!(stderr.contains(code), "the CLI reports {code}: {stderr}");
    };
    let principal_id = |stdout: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix("principal_id: "))
            .expect("create-principal prints the principal id")
            .to_owned()
    };
    let create = ["principal", "credential", "create-principal"];
    let family = ["--workload-name", "checkout"];
    let set = ["principal", "credential", "set-restriction", "--principal"];

    // Create without a family is unrestricted; with one, the account is that
    // family's runtime account. A credential administrator cannot do the latter.
    let free = principal_id(&succeeded(
        &run(
            &[
                &create[..],
                &["--name", "cli-free", "--grant", "viewer:all"],
            ]
            .concat(),
            &admin_token,
        )
        .await,
    ));
    let checkout = principal_id(&succeeded(
        &run(
            &[&create[..], &["--name", "cli-checkout"], &family[..]].concat(),
            &admin_token,
        )
        .await,
    ));
    refused(
        &run(
            &[&create[..], &["--name", "cli-denied"], &family[..]].concat(),
            &credentials_token,
        )
        .await,
        "WYRD_PERMISSION_403_DENIED_RBAC",
    );

    // The listing shows the family beside its account and nothing beside the
    // unrestricted one.
    let listed = succeeded(&run(&["principal", "list", "--kind", "service"], &admin_token).await);
    let line = |id: &str| {
        listed
            .lines()
            .find(|line| line.starts_with(id))
            .unwrap_or_else(|| panic!("{id} is listed: {listed}"))
            .to_owned()
    };
    assert!(
        line(&checkout).ends_with("cli-checkout  Service/checkout"),
        "{listed}"
    );
    assert!(line(&free).ends_with("cli-free"), "{listed}");

    // One family, one live account: a second claim is a conflict.
    refused(
        &run(
            &[&set[..], &[free.as_str()], &family[..]].concat(),
            &admin_token,
        )
        .await,
        "WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT",
    );
    // Releasing the holder frees the family; setting it is idempotent.
    assert_eq!(
        succeeded(&run(&[&set[..], &[checkout.as_str()]].concat(), &admin_token).await),
        format!("{checkout}: unrestricted\n")
    );
    for _ in 0..2 {
        assert_eq!(
            succeeded(
                &run(
                    &[&set[..], &[free.as_str()], &family[..]].concat(),
                    &admin_token
                )
                .await
            ),
            format!("{free}: restricted to Service/checkout\n")
        );
    }

    // Refusals: a User account, a credential administrator, a half-named
    // family, and a malformed id.
    refused(
        &run(
            &[&set[..], &[user.id().to_string().as_str()], &family[..]].concat(),
            &admin_token,
        )
        .await,
        "WYRD_SPEC_400_VALIDATION",
    );
    refused(
        &run(
            &[&set[..], &[checkout.as_str()], &family[..]].concat(),
            &credentials_token,
        )
        .await,
        "WYRD_PERMISSION_403_DENIED_RBAC",
    );
    refused(
        &run(
            &[&set[..], &[checkout.as_str(), "--workload-kind", "Agent"]].concat(),
            &admin_token,
        )
        .await,
        "--workload-kind",
    );
    assert!(
        !run(&[&set[..], &["not-a-uuid"]].concat(), &admin_token)
            .await
            .status
            .success(),
        "a malformed principal id is refused"
    );

    // A workload binding names the account and a default workload root.
    server
        .seed_workload_issuer(ISSUER)
        .await
        .expect("trusted issuer seeds");
    let workload_uid = uuid::Uuid::now_v7().to_string();
    let binding = ["auth", "workload-binding"];
    let added = succeeded(
        &run(
            &[
                &binding[..],
                &["add", "--issuer", ISSUER, "--subject", "checkout-runner"],
                &[
                    "--principal",
                    free.as_str(),
                    "--workload-uid",
                    workload_uid.as_str(),
                ],
            ]
            .concat(),
            &admin_token,
        )
        .await,
    );
    assert!(added.contains(&format!("principal_id: {free}")), "{added}");
    assert!(
        added.contains(&format!("workload_uid: {workload_uid}")),
        "{added}"
    );
    let bindings = succeeded(&run(&[&binding[..], &["list"]].concat(), &admin_token).await);
    assert!(
        bindings.contains(&format!("{ISSUER} / checkout-runner \u{2192} {free}")),
        "{bindings}"
    );
    refused(
        &run(
            &[
                &binding[..],
                &["add", "--issuer", ISSUER, "--subject", "nobody"],
                &["--principal", user.id().to_string().as_str()],
            ]
            .concat(),
            &admin_token,
        )
        .await,
        "WYRD_AUTH_404_ADMIN_NOT_FOUND",
    );

    stop_served(server, shutdown, serve_handle).await;
}

/// An administrator creates a local User, with the password on standard
/// input, and invites another by Role name through the CLI; a caller that is
/// no tenant administrator is refused both with the server's stable error.
///
/// # Panics
/// Panics when the server or a bootstrap fails, or a command succeeds,
/// fails or prints contrary to the contract.
#[tokio::test]
async fn principal_user_cli_journey() {
    let (server, base_url, shutdown, serve_handle) = start_served("principal user").await;
    let admin = server
        .bootstrap_service("cli-user-admin", &["admin"])
        .await
        .expect("administrator bootstraps");
    let admin_token = machine_token(&server, &admin).await;
    let viewer = server
        .bootstrap_service("cli-user-viewer", &["viewer"])
        .await
        .expect("unprivileged caller bootstraps");
    let viewer_token = machine_token(&server, &viewer).await;
    let create = |token: String| {
        let base_url = base_url.clone();
        tokio::task::spawn_blocking(move || {
            let mut child = Command::cargo_bin("wyrd")
                .expect("wyrd binary builds")
                .args([
                    "principal",
                    "user",
                    "create",
                    "--username",
                    "development",
                    "--grant",
                    "admin:all",
                    "--server",
                    &base_url,
                ])
                .env("WYRD_ACCESS_TOKEN", token)
                .env_remove("WYRD_API_KEY")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("wyrd command runs");
            std::io::Write::write_all(
                &mut child.stdin.take().expect("stdin is piped"),
                b"quartz heron 150\n",
            )
            .expect("password is written");
            child.wait_with_output().expect("wyrd command exits")
        })
    };

    let created = create(admin_token.clone())
        .await
        .expect("CLI subprocess joins");
    let stdout = String::from_utf8_lossy(&created.stdout);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    assert!(stdout.contains("username: development"), "{stdout}");
    assert!(
        !stdout.contains("quartz heron 150")
            && !String::from_utf8_lossy(&created.stderr).contains("quartz heron 150"),
        "the password is never printed"
    );

    let invite = |token: String| {
        run_cli_async(
            vec![
                "principal".to_owned(),
                "user".to_owned(),
                "invite".to_owned(),
                "--recipient".to_owned(),
                "ada@example.test".to_owned(),
                "--recipient".to_owned(),
                "grace@example.test".to_owned(),
                "--grant".to_owned(),
                "editor:all".to_owned(),
                "--server".to_owned(),
                base_url.clone(),
            ],
            token,
        )
    };
    let invited = invite(admin_token).await;
    let stdout = String::from_utf8_lossy(&invited.stdout);
    assert!(
        invited.status.success(),
        "{}",
        String::from_utf8_lossy(&invited.stderr)
    );
    let links: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("invitation_link: "))
        .collect();
    assert_eq!(links.len(), 2, "one link per recipient: {stdout}");
    assert!(links[0] != links[1], "{stdout}");
    for link in links {
        let (page, code) = link.split_once("#invitation=").expect("code in fragment");
        assert!(page.ends_with("/signup"), "{link}");
        assert_eq!(code.len(), 43);
    }
    assert!(stdout.contains("recipient: grace@example.test"), "{stdout}");
    assert!(stdout.contains("delivery: not_emailed"), "{stdout}");

    for refused in [
        create(viewer_token.clone())
            .await
            .expect("CLI subprocess joins"),
        invite(viewer_token).await,
    ] {
        assert!(!refused.status.success(), "a viewer must not manage Users");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("WYRD_PERMISSION_403_DENIED_RBAC"),
            "{stderr}"
        );
    }

    stop_served(server, shutdown, serve_handle).await;
}

/// Offline administrator recovery after a real clean `wyrd init` without SMTP:
/// run `wyrd init --tenant local --non-interactive` on a pseudo-terminal, lose
/// the generated initial password, use the saved administrator credential with
/// `wyrd principal list --kind user` to discover the `admin` User id, issue a
/// one-time reset code with `wyrd principal user password-reset <principal-id>`
/// (refused to non-admins), redeem the code at the returned reset URL without
/// auto-login (revoking prior password sessions and related CLI renewals while
/// keeping headless API keys alive), reject replay, and complete a fresh human
/// password login.
///
/// # Panics
/// Panics when `wyrd init`, discovery, CLI reset, redaction, revocation, replay
/// refusal, or fresh login differs.
#[tokio::test(flavor = "multi_thread")]
async fn password_reset_recovers_local_admin_without_smtp() {
    use secrecy::ExposeSecret as _;
    use serde_json::json;
    use wyrd_client::global_config::GlobalConfig;

    let local = crate::pg_tests::LocalDev::new().await;
    let mut command = local.command();
    command.args(["init", "--tenant", "local", "--non-interactive"]);
    let mut init = crate::pg_tests::Guided::spawn(command);
    init.expect("Local Wyrd ready at ").await;
    let shown = |label: &str| {
        init.printed
            .lines()
            .find_map(|line| line.trim().strip_prefix(label))
            .map(str::to_owned)
    };
    assert_eq!(shown("username: ").as_deref(), Some("admin"));
    let initial_pw = shown("password: ").expect("wyrd init discloses the initial password");
    let tenant = "local".to_owned();
    let base_url = format!("http://{}", local.bind);
    let ui_origin = "http://localhost:8080".to_owned();
    let admin_key = GlobalConfig::local_api_key(&local.environment())
        .expect("saved credentials.toml is protected")
        .expect("wyrd init saved administrator api_key")
        .expose_secret()
        .to_owned();

    let http = reqwest::Client::new();
    let new_pw = "recovered admin password 2026";

    // Sign in with the initial password so we can prove reset revokes it.
    let old_login = http
        .post(format!("{base_url}/auth/browser/password/login"))
        .header("origin", &ui_origin)
        .json(&json!({
            "tenant": tenant,
            "username": "admin",
            "password": initial_pw
        }))
        .send()
        .await
        .expect("initial login");
    assert_eq!(old_login.status(), StatusCode::OK);
    let old_cookie = old_login
        .headers()
        .get("set-cookie")
        .expect("cookie set")
        .to_str()
        .expect("ascii")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_owned();

    // Complete a CLI device login anchored to that password session so we can
    // prove password reset revokes its refresh token too.
    let device = http
        .post(format!("{base_url}/auth/device_authorization"))
        .form(&[("client_id", "wyrd-cli"), ("tenant", tenant.as_str())])
        .send()
        .await
        .expect("device authorization starts");
    assert_eq!(device.status(), StatusCode::OK);
    let device_body: serde_json::Value = device.json().await.expect("device json");
    let device_code = device_body["device_code"]
        .as_str()
        .expect("device_code")
        .to_owned();
    let user_code = device_body["user_code"]
        .as_str()
        .expect("user_code")
        .to_owned();
    let approved = http
        .post(format!("{base_url}/auth/device"))
        .header("origin", &ui_origin)
        .header("cookie", &old_cookie)
        .form(&[
            ("tenant", tenant.as_str()),
            ("user_code", user_code.as_str()),
            ("decision", "approve"),
        ])
        .send()
        .await
        .expect("device approves");
    assert_eq!(approved.status(), StatusCode::OK);
    let polled = http
        .post(format!("{base_url}/auth/token"))
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", "wyrd-cli"),
            ("device_code", device_code.as_str()),
        ])
        .send()
        .await
        .expect("device token polls");
    assert_eq!(polled.status(), StatusCode::OK);
    let cli_tokens: serde_json::Value = polled.json().await.expect("cli token json");
    let cli_refresh = cli_tokens["refresh_token"]
        .as_str()
        .expect("cli refresh_token")
        .to_owned();

    // Create a viewer service account using the saved admin key to verify
    // non-admins are refused password-reset issuance.
    let exchanged = http
        .post(format!("{base_url}/auth/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", admin_key.as_str()),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
        .expect("admin key exchanges");
    assert_eq!(exchanged.status(), StatusCode::OK);
    let admin_token = exchanged.json::<serde_json::Value>().await.expect("jwt")["access_token"]
        .as_str()
        .expect("access_token")
        .to_owned();
    let viewer_svc = http
        .post(format!("{base_url}/v1/tenants/{tenant}/principals"))
        .header("x-wyrd-access-token", format!("Bearer {admin_token}"))
        .json(&json!({
            "name": "reset-viewer-svc",
            "assignments": [{ "role": "viewer", "scope": "all" }]
        }))
        .send()
        .await
        .expect("viewer service creates");
    assert_eq!(viewer_svc.status(), StatusCode::OK);
    let viewer_key = viewer_svc
        .json::<serde_json::Value>()
        .await
        .expect("viewer json")["credential"]
        .as_str()
        .expect("viewer key")
        .to_owned();

    // Lose the initial password; discover the local admin's id via CLI using
    // the saved administrator credential.
    let listed = run_cli_async_with_credential(
        vec![
            "principal".to_owned(),
            "list".to_owned(),
            "--kind".to_owned(),
            "user".to_owned(),
            "--server".to_owned(),
            base_url.clone(),
        ],
        "WYRD_API_KEY",
        admin_key.clone(),
    )
    .await;
    let listed_out = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let admin_user_id = listed_out
        .lines()
        .find_map(|line| {
            let mut cols = line.split_whitespace();
            let id = cols.next()?;
            uuid::Uuid::parse_str(id).ok()?;
            line.contains("admin").then(|| id.to_owned())
        })
        .expect("wyrd principal list --kind user prints the admin user id");

    // A viewer credential cannot issue a password reset.
    let refused = run_cli_async_with_credential(
        vec![
            "principal".to_owned(),
            "user".to_owned(),
            "password-reset".to_owned(),
            admin_user_id.clone(),
            "--server".to_owned(),
            base_url.clone(),
        ],
        "WYRD_API_KEY",
        viewer_key,
    )
    .await;
    assert!(!refused.status.success());
    let refused_err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_err.contains("WYRD_PERMISSION_403_DENIED_RBAC"),
        "{refused_err}"
    );

    // Issue the reset code offline without SMTP using the saved admin API key.
    let issued = run_cli_async_with_credential(
        vec![
            "principal".to_owned(),
            "user".to_owned(),
            "password-reset".to_owned(),
            admin_user_id.clone(),
            "--server".to_owned(),
            base_url.clone(),
        ],
        "WYRD_API_KEY",
        admin_key.clone(),
    )
    .await;
    let stdout = String::from_utf8_lossy(&issued.stdout);
    assert!(
        issued.status.success(),
        "{}",
        String::from_utf8_lossy(&issued.stderr)
    );
    let field = |name: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}: ")))
            .expect("field present")
            .to_owned()
    };
    let reset_url = field("reset_url");
    let reset_code = field("reset_code");
    assert_eq!(field("principal_id"), admin_user_id);
    assert!(
        reset_url.ends_with(&format!("/t/{tenant}/reset")),
        "{reset_url}"
    );
    assert!(
        !reset_url.contains(&reset_code),
        "reset code must be separate from URL: {reset_url}"
    );
    assert!(
        !reset_url.contains('?'),
        "no proof in query string: {reset_url}"
    );

    // Redeem the code: no auto-login, single-use, old session & CLI renewal revoked.
    let redeemed = http
        .post(format!("{base_url}/auth/browser/password/reset"))
        .header("origin", &ui_origin)
        .json(&json!({
            "tenant": tenant,
            "reset_code": reset_code,
            "new_password": new_pw
        }))
        .send()
        .await
        .expect("reset redeems");
    assert_eq!(redeemed.status(), StatusCode::NO_CONTENT);
    assert!(
        !redeemed.headers().contains_key("set-cookie"),
        "password reset must not auto-login"
    );

    // Replay is refused.
    let replay = http
        .post(format!("{base_url}/auth/browser/password/reset"))
        .header("origin", &ui_origin)
        .json(&json!({
            "tenant": tenant,
            "reset_code": reset_code,
            "new_password": "another password attempt 2026"
        }))
        .send()
        .await
        .expect("replay");
    assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);

    // Prior password session and its CLI renewal token are both revoked.
    let dead_session = http
        .get(format!("{base_url}/auth/browser/session?tenant={tenant}"))
        .header("cookie", &old_cookie)
        .send()
        .await
        .expect("old session check");
    assert_eq!(dead_session.status(), StatusCode::UNAUTHORIZED);
    let dead_refresh = http
        .post(format!("{base_url}/auth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", "wyrd-cli"),
            ("refresh_token", cli_refresh.as_str()),
        ])
        .send()
        .await
        .expect("old cli refresh");
    assert!(
        dead_refresh.status().is_client_error(),
        "CLI refresh token must be revoked after password reset: {}",
        dead_refresh.status()
    );

    // Saved headless administrator API key still works.
    let still_exchanges = http
        .post(format!("{base_url}/auth/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", admin_key.as_str()),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
        .expect("headless key exchange");
    assert_eq!(
        still_exchanges.status(),
        StatusCode::OK,
        "headless admin key must survive password reset"
    );

    // Fresh human login succeeds with the new password and fails with the old one.
    let bad_login = http
        .post(format!("{base_url}/auth/browser/password/login"))
        .header("origin", &ui_origin)
        .json(&json!({
            "tenant": tenant,
            "username": "admin",
            "password": initial_pw
        }))
        .send()
        .await
        .expect("old password login");
    assert_eq!(bad_login.status(), StatusCode::UNAUTHORIZED);
    let fresh_login = http
        .post(format!("{base_url}/auth/browser/password/login"))
        .header("origin", &ui_origin)
        .json(&json!({
            "tenant": tenant,
            "username": "admin",
            "password": new_pw
        }))
        .send()
        .await
        .expect("fresh login");
    assert_eq!(fresh_login.status(), StatusCode::OK);
    assert!(fresh_login.headers().contains_key("set-cookie"));

    init.interrupt().await;
}
