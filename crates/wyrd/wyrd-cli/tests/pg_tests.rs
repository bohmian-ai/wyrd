//! Local startup through the installed CLI and real serving binary, isolated
//! from the user's credentials, database, working directory, and MCP hosts.

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use wyrd_client::bifrost::BifrostOptions;

use rmcp::ServiceExt as _;
use rmcp::model::{GetPromptRequestParams, Role};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use wyrd_client::bifrost::{Correlation, TableConfig};
use wyrd_client::cards::{CardSelector, Cards};
use wyrd_client::environment::Environment;
use wyrd_client::saved_login::{SavedLogin, SavedLogins, canonical_origin};
use wyrd_client::{Bifrost, GlobalConfig, WyrdClient};
use wyrd_dev_fixtures::pg::UnmigratedDatabase;
use wyrd_spec::auth::{SecretBearer, TokenResponse, TokenType};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::TenantSlug;
use wyrd_testing::reserve_loopback_addr;

use crate::mcp_journey::{Proxy, list_tables_through_proxy, wyrd};

/// A fresh external database, installed artifacts, and one owned CLI process.
pub(crate) struct LocalDev {
    /// Foreground CLI until it has been interrupted and reaped.
    child: Option<Child>,
    /// Captured stdout drained continuously, so logs cannot block the child.
    stdout: Option<JoinHandle<String>>,
    /// Redacted stderr drained continuously, independently of stdout.
    stderr: Option<JoinHandle<String>>,
    /// Temporary deployment and user files; survives safe reruns.
    pub(crate) home: tempfile::TempDir,
    /// Owns the initially empty database until every child has stopped.
    _database: UnmigratedDatabase,
    /// Ordinary database-owner URL passed only through child environments.
    dsn: SecretString,
    /// HTTP socket reserved independently for each fixture.
    pub(crate) bind: String,
    /// Isolated gRPC listener used by the normal server.
    grpc: String,
    /// Isolated Bifrost peer listener used by the normal server.
    peer: String,
    /// The JSON readiness result of the current start, when JSON was used.
    ready: Option<serde_json::Value>,
}

impl LocalDev {
    /// Create a deployment with no migrations, root, tenant, or saved key.
    /// The installer is already present, as on a later installed-CLI run,
    /// using the checkout's `wyrd-server` binary compiled with embedded SPA
    /// assets; signed-download behavior has its own release-service journeys.
    ///
    /// # Panics
    /// Panics when the managed database, compiled binary, or fixture files
    /// cannot be prepared. Build `wyrd-server` with `WYRD_REQUIRE_SPA=1`
    /// through mise before this target.
    pub(crate) async fn new() -> Self {
        let database = UnmigratedDatabase::create()
            .await
            .expect("empty managed database");
        let dsn = database.url().expect("fixture database URL");
        let home = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("isolated home");
        let version = env!("CARGO_PKG_VERSION");
        let root = home.path().join("wyrd/server");
        let binary = assert_cmd::cargo::cargo_bin("wyrd").with_file_name("wyrd-server");
        assert!(
            binary.is_file(),
            "build the production wyrd-server binary through mise first"
        );
        install_real_server_bundle(&root, &binary, version).await;
        Self {
            child: None,
            stdout: None,
            stderr: None,
            home,
            _database: database,
            dsn,
            bind: free_bind(),
            grpc: free_bind(),
            peer: free_bind(),
            ready: None,
        }
    }

    /// A fresh process resolving only the fixture's saved local files.
    pub(crate) fn command(&self) -> Command {
        let mut command = wyrd(self.home.path());
        command
            .current_dir(self.home.path())
            .env("WYRD_DATABASE_URL", self.dsn.expose_secret())
            .env_remove("WYRD_PLATFORM_DATABASE_URL")
            .env_remove("WYRD_STORAGE_URL")
            .env_remove("WYRD_CONFIG_PATH")
            .env("APP_ENV", "development")
            .env("WYRD_SERVER_BIND", &self.bind)
            .env("WYRD_GRPC_BIND", &self.grpc)
            .env("WYRD_BIFROST_PEER_BIND_ADDR", &self.peer)
            .env("WYRD_METRICS_BIND", "127.0.0.1:0")
            .env_remove("RUST_LOG");
        command
    }

    /// Start local setup and wait for its explicit client-ready message,
    /// which names the production UI's address.
    ///
    /// # Panics
    /// Panics when startup fails, hangs beyond its readiness budget, omits
    /// the UI, or puts credentials in stdout. An unsuccessful child is
    /// settled before panic.
    async fn start(&mut self, hosts: &[&str]) {
        let mut command = self.command();
        command.args(["init", "--tenant", "local"]);
        for host in hosts {
            command.args(["--host", host]);
        }
        self.start_with(command).await;
    }

    /// Start unattended JSON-mode setup and wait for its readiness result.
    ///
    /// # Panics
    /// Panics as [`LocalDev::start`] does, or when anything but the one
    /// readiness line reaches stdout before readiness.
    async fn start_json(&mut self) {
        let mut command = self.command();
        command.args([
            "init",
            "--tenant",
            "local",
            "--non-interactive",
            "--format",
            "json",
        ]);
        self.start_with(command).await;
        let ready = self.ready.as_ref().expect("a JSON readiness result");
        assert_eq!(ready["ready"], true);
    }

    /// Spawn the prepared `wyrd init` command and wait for readiness.
    ///
    /// # Panics
    /// Panics as [`LocalDev::start`] does.
    async fn start_with(&mut self, mut command: Command) {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("installed CLI starts");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout pipe"));
        let mut stderr = child.stderr.take().expect("stderr pipe");
        let errors = tokio::spawn(async move {
            let mut bytes = Vec::new();
            stderr
                .read_to_end(&mut bytes)
                .await
                .expect("stderr drained");
            String::from_utf8_lossy(&bytes).into_owned()
        });
        let mut printed = String::new();
        let ready = tokio::time::timeout(Duration::from_secs(150), async {
            loop {
                let mut line = String::new();
                if stdout.read_line(&mut line).await.expect("startup output") == 0 {
                    return false;
                }
                let json = serde_json::from_str::<serde_json::Value>(&line)
                    .ok()
                    .filter(|value| value["ready"] == true);
                let ready = line.starts_with("Local Wyrd ready at ") || json.is_some();
                printed.push_str(&line);
                if ready {
                    if let Some(json) = json {
                        assert_eq!(printed, line, "JSON mode prints only its readiness result");
                        self.ready = Some(json);
                    }
                    return true;
                }
            }
        })
        .await
        .unwrap_or(false);
        if !ready {
            if let Some(pid) = child.id() {
                Command::new("kill")
                    .args(["-INT", &pid.to_string()])
                    .status()
                    .await
                    .expect("interrupt failed setup");
            }
            child.wait().await.expect("failed child reaped");
            panic!(
                "local startup failed: {printed}\n{}",
                errors.await.expect("stderr captured")
            );
        }
        assert!(
            !printed.contains("wyrd_sk_")
                && !printed.contains("wyrd_global_")
                && !printed.contains(self.dsn.expose_secret()),
            "startup stdout carries no secrets"
        );
        assert!(
            printed.contains(&format!("http://{}", self.bind)),
            "the ready message names the server/UI origin: {printed}"
        );
        self.stdout = Some(tokio::spawn(async move {
            let mut remainder = String::new();
            stdout
                .read_to_string(&mut remainder)
                .await
                .expect("stdout drained");
            printed.push_str(&remainder);
            printed
        }));
        self.stderr = Some(errors);
        self.child = Some(child);
    }

    /// Interrupt only the CLI and prove it settles its owned server and UI,
    /// returning its captured stdout and stderr for further leak checks.
    ///
    /// # Panics
    /// Panics when interruption fails, the CLI reports a different status,
    /// credentials reach output, or the server or UI listener remains active.
    async fn stop(&mut self, signal: &str) -> String {
        let mut child = self.child.take().expect("running CLI");
        let pid = child.id().expect("live CLI pid");
        assert!(
            Command::new("kill")
                .args([signal, &pid.to_string()])
                .status()
                .await
                .expect("interrupt CLI")
                .success()
        );
        assert_eq!(child.wait().await.expect("CLI reaped").code(), Some(130));
        let stdout = self
            .stdout
            .take()
            .expect("stdout capture")
            .await
            .expect("stdout joined");
        let stderr = self
            .stderr
            .take()
            .expect("stderr capture")
            .await
            .expect("stderr joined");
        let key = fs::read_to_string(self.home.path().join("wyrd/credentials.toml"))
            .expect("saved credential");
        let environment = self.environment();
        let secret = GlobalConfig::local_api_key(&environment)
            .expect("protected key")
            .expect("key saved");
        assert!(
            !stdout.contains(secret.expose_secret()) && !stderr.contains(secret.expose_secret())
        );
        assert!(
            !stderr.contains("wyrd_sk_") && !stderr.contains("wyrd_global_"),
            "stderr carries no tenant or platform credentials"
        );
        assert!(key.contains("api_key"));
        assert!(
            TcpListener::bind(&self.bind).is_ok(),
            "the server's listener is closed after interrupting its CLI"
        );
        stdout + &stderr
    }

    /// Use the embedded SPA and browser authentication endpoints directly at
    /// the server's public origin: HTML shell, hashed JS asset, device page,
    /// and exact-Origin enforcement.
    ///
    /// # Panics
    /// Panics when the SPA HTML or hashed asset fails to load, `/auth/device`
    /// fails, or cross-origin requests are not rejected.
    async fn sign_in_through_ui(&self) {
        let origin = format!("http://{}", self.bind);
        let browser = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("browser client");
        let root = browser
            .get(format!("{origin}/"))
            .send()
            .await
            .expect("embedded SPA root");
        assert_eq!(root.status(), 200);
        assert_eq!(
            root.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        let html = root.text().await.expect("root html");
        let script = html
            .split("src=\"")
            .skip(1)
            .filter_map(|tail| tail.split('"').next())
            .find(|src| {
                src.starts_with("/assets/")
                    && Path::new(src)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
            })
            .expect("embedded SPA root references a hashed /assets/*.js script")
            .to_owned();
        let asset = browser
            .get(format!("{origin}{script}"))
            .send()
            .await
            .expect("hashed SPA asset");
        assert_eq!(asset.status(), 200);
        assert!(
            asset
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("text/javascript")),
            "asset must be JS"
        );
        assert!(!asset.bytes().await.expect("asset bytes").is_empty());

        let device = browser
            .get(format!(
                "{origin}/auth/device?tenant=local&user_code=ABCD-EFGH"
            ))
            .send()
            .await
            .expect("device page at the server origin");
        assert_eq!(device.status(), 200);
        assert!(
            device
                .text()
                .await
                .expect("device page")
                .contains("Approve a Wyrd CLI login"),
            "the server's device page answered"
        );
        let unknown = browser
            .post(format!("{origin}/auth/device"))
            .header("origin", &origin)
            .form(&[
                ("tenant", "local"),
                ("user_code", "ABCD-EFGH"),
                ("decision", "approve"),
            ])
            .send()
            .await
            .expect("device approval at the server origin");
        assert_eq!(unknown.status(), 400);
        let foreign = browser
            .post(format!("{origin}/auth/device"))
            .header("origin", "http://evil.invalid")
            .form(&[
                ("tenant", "local"),
                ("user_code", "ABCD-EFGH"),
                ("decision", "approve"),
            ])
            .send()
            .await
            .expect("cross-origin device post");
        assert_eq!(foreign.status(), 403);
    }

    /// Sign the first-use `admin` User in with `password` through the direct
    /// Rust browser password login API, verify session resolution, and fetch
    /// the tenant SPA page.
    ///
    /// # Panics
    /// Panics when sign-in, session verification, or tenant SPA delivery fails.
    async fn sign_in_with_password(&self, password: &str) {
        let origin = format!("http://{}", self.bind);
        let browser = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("browser client");
        let signed_in = browser
            .post(format!("{origin}/auth/browser/password/login"))
            .header("origin", &origin)
            .json(&json!({
                "tenant": "local",
                "username": "admin",
                "password": password,
            }))
            .send()
            .await
            .expect("password sign-in");
        assert_eq!(signed_in.status(), 200, "password sign-in succeeds");
        let session = signed_in
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|cookie| cookie.to_str().ok()?.split(';').next())
            .collect::<Vec<_>>()
            .join("; ");
        assert!(
            session.contains("wyrd_session_local="),
            "password sign-in sets the tenant session cookie: {session}"
        );
        let checked = browser
            .get(format!("{origin}/auth/browser/session?tenant=local"))
            .header("cookie", &session)
            .send()
            .await
            .expect("session check");
        assert_eq!(checked.status(), 200);
        let page = browser
            .get(format!("{origin}/t/local"))
            .header("cookie", &session)
            .send()
            .await
            .expect("signed-in tenant SPA page");
        assert_eq!(page.status(), 200);
        assert!(
            !page.text().await.expect("tenant page").contains(password),
            "the page carries no credential"
        );
    }

    /// Run a fresh `wyrd <args>` that reads the saved local files, piping
    /// `stdin` to it as the quickstart does for a managed secret.
    ///
    /// # Panics
    /// Panics when the command cannot be spawned, fed, or reaped.
    async fn stdin_command(&self, args: &[&str], stdin: &str) -> std::process::Output {
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("fresh CLI starts");
        let mut input = child.stdin.take().expect("stdin pipe");
        tokio::io::AsyncWriteExt::write_all(&mut input, stdin.as_bytes())
            .await
            .expect("stdin written");
        drop(input);
        child.wait_with_output().await.expect("fresh CLI exits")
    }

    /// Credentials-test environment containing no exported key or endpoint.
    ///
    /// # Panics
    /// Panics if the temporary home path is not UTF-8, which the fixture's
    /// `tempfile` location never produces on supported hosts.
    pub(crate) fn environment(&self) -> Environment {
        Environment::from([(
            "WYRD_CONFIG_HOME",
            self.home.path().join("wyrd").to_str().expect("UTF-8 home"),
        )])
    }

    /// Build a new shared client from the files local setup saved.
    ///
    /// # Panics
    /// Panics when local setup's public configuration is unusable.
    fn client(&self) -> WyrdClient {
        WyrdClient::from_environment(self.environment()).expect("fresh client resolves saved key")
    }
}

/// Reserve one loopback address for a child listener through the shared
/// test-port reserver, whose cross-process claim keeps every sibling test
/// process, `WyrdTestServer` included, off the same port until this process
/// exits.
///
/// # Panics
/// Panics when no loopback port can be reserved.
fn free_bind() -> String {
    reserve_loopback_addr()
        .expect("a free loopback port is reserved")
        .to_string()
}

/// Every tenant slug in the deployment database at `dsn`, read in an
/// operator session because tenant rows are hidden from ordinary sessions.
///
/// # Panics
/// Panics when the database cannot be reached or the read fails.
async fn tenant_slugs(dsn: &SecretString) -> Vec<String> {
    let pool = sqlx::PgPool::connect(dsn.expose_secret())
        .await
        .expect("deployment database connects");
    let mut operator = pool.begin().await.expect("operator transaction");
    sqlx::query("SELECT set_config('app.operator', 'on', true)")
        .execute(&mut *operator)
        .await
        .expect("operator session");
    let slugs = sqlx::query_scalar("SELECT slug FROM platform.tenants ORDER BY slug")
        .fetch_all(&mut *operator)
        .await
        .expect("tenant slugs");
    drop(operator);
    pool.close().await;
    slugs
}

/// First use migrates an empty database, saves a private key and both
/// endpoints, serves the production UI with its sign-in, and supports fresh CLI writes and client reads outside the
/// checkout. Unattended JSON mode refuses missing input before any side
/// effect and an occupied listener by stage, each as one stderr document,
/// then prints one readiness line and keeps serving while the client works;
/// its progress and server output reach only the named diagnostic log. A stale saved gRPC destination is replaced by the selected
/// custom loopback listener, which also governs a non-loopback server-file
/// setting, and a fresh saved client writes Bifrost rows over it.
///
/// # Panics
/// Panics when bootstrap, the public write/read, or process cleanup fails,
/// or when the stale destination receives a connection.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches the built server and production UI; run via `mise run test:local-dev:journey`"]
async fn init_first_run_is_client_ready() {
    let mut local = LocalDev::new().await;
    let stale = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stale gRPC destination");
    let config = local.home.path().join("wyrd/config.toml");
    fs::write(
        &config,
        format!(
            "# retain unrelated settings\n[client]\ngrpc_url = \"http://{}\"\n",
            stale.local_addr().expect("stale address")
        ),
    )
    .expect("stale client config");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).expect("protected config");
    let server_file = local.home.path().join(".config/wyrd");
    fs::create_dir_all(&server_file).expect("server file directory");
    fs::write(
        server_file.join("server.toml"),
        format!(
            "[grpc]\nbind = \"0.0.0.0:{}\"\n",
            local.grpc.rsplit_once(':').expect("port").1
        ),
    )
    .expect("non-loopback server file");
    let json_args = [
        "init",
        "--tenant",
        "local",
        "--non-interactive",
        "--format",
        "json",
    ];
    let missing = local
        .command()
        .env_remove("WYRD_DATABASE_URL")
        .args(json_args)
        .output()
        .await
        .expect("missing-input run");
    let refused = json_failure(&missing);
    assert_eq!(refused["details"]["stage"], "input");
    assert!(
        refused["details"]["log"].is_null(),
        "nothing has run: {refused}"
    );
    assert!(!local.home.path().join("wyrd/server/logs").exists());
    let occupied = TcpListener::bind(&local.bind).expect("occupy the HTTP listener");
    let busy = local
        .command()
        .args(json_args)
        .output()
        .await
        .expect("occupied-listener run");
    drop(occupied);
    let refused = json_failure(&busy);
    assert_eq!(refused["details"]["stage"], "listener");
    let log = local.home.path().join("wyrd/server/logs/server-dev.log");
    assert_eq!(refused["details"]["log"], log.to_str().expect("UTF-8 log"));
    local.start_json().await;
    local.sign_in_through_ui().await;
    let ready = local.ready.clone().expect("readiness result");
    assert_eq!(ready["endpoint"], format!("http://{}", local.bind));
    assert_eq!(ready["grpc"], format!("http://{}", local.grpc));
    assert_eq!(ready["tenant"], "local");
    assert_eq!(ready["ui"], format!("http://{}", local.bind));
    assert_eq!(ready["log"], log.to_str().expect("UTF-8 log"));
    assert_eq!(ready["mcp"], serde_json::Value::Null);
    assert_eq!(
        ready["gateway"],
        "not configured: configure it later with wyrd gateway deployment put --file"
    );
    let startup = fs::read_to_string(&log).expect("diagnostic log");
    assert!(
        !startup
            .lines()
            .any(|line| line.contains("ERROR") && line.contains("/readyz")),
        "startup readiness polls log no ERROR: {startup}"
    );
    let global = GlobalConfig::load_in(&local.environment()).expect("saved config");
    let dev = &global.dev;
    assert_eq!(dev.tenant.as_deref(), Some("local"));
    assert_eq!(dev.bind.as_deref(), Some(local.bind.as_str()));
    assert_eq!(dev.grpc_bind.as_deref(), Some(local.grpc.as_str()));
    let storage = local.home.path().join("wyrd/server/data/storage");
    assert_eq!(
        dev.storage_url.as_deref(),
        Some(
            url::Url::from_file_path(&storage)
                .expect("absolute")
                .as_str()
        )
    );
    assert!(storage.is_dir() && !local.home.path().join(".wyrd").exists());
    assert_eq!(
        dev.bifrost_data_dir.as_deref().map(Path::new),
        Some(local.home.path().join("wyrd/server/data/bifrost").as_path())
    );
    let general = fs::read_to_string(&config).expect("saved config text");
    assert!(!general.contains(local.dsn.expose_secret()) && !general.contains("wyrd_sk_"));
    let (database, _) = GlobalConfig::local_databases(&local.environment()).expect("protected");
    assert_eq!(
        database.expect("saved database").expose_secret(),
        local.dsn.expose_secret()
    );
    let saved = global.client;
    assert_eq!(saved.grpc_url, Some(format!("http://{}", local.grpc)));
    assert!(
        fs::read_to_string(&config)
            .expect("saved config text")
            .contains("# retain unrelated settings")
    );
    let table = TableConfig::from_json_schema(
        "bifrost.datasets.local_rows",
        &json!({
            "type": "object",
            "properties": { "id": { "type": "integer" } },
            "required": ["id"],
        }),
    )
    .expect("table declares");
    let writer = Bifrost::connect_with(
        &local.client(),
        BifrostOptions {
            table: Some(table),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("saved gRPC destination connects");
    writer.register().await.expect("table registers");
    writer
        .insert(
            serde_json::to_vec(&json!({ "id": 1 })).expect("row serializes"),
            Correlation::default(),
        )
        .expect("row inserts");
    writer.shutdown().await.expect("gRPC write is acknowledged");
    let rows: Vec<serde_json::Value> =
        Bifrost::connect_with(&local.client(), BifrostOptions::default())
            .await
            .expect("fresh reader")
            .sql_as("SELECT id FROM bifrost.datasets.local_rows", &[])
            .await
            .expect("fresh saved client reads");
    assert_eq!(rows, [json!({ "id": 1 })]);
    assert!(
        tokio::time::timeout(Duration::ZERO, stale.accept())
            .await
            .is_err(),
        "no bearer or data reaches the stale gRPC destination"
    );
    let listed = local
        .command()
        .arg("list")
        .output()
        .await
        .expect("documented fresh CLI list");
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let prompt = local.home.path().join("ask-prompt.yaml");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../fixtures/cards/gateway_inference/ask-prompt.yaml"),
        &prompt,
    )
    .expect("checked-in prompt copied outside checkout");
    let applied = local
        .command()
        .args(["declare", prompt.to_str().expect("UTF-8 prompt")])
        .output()
        .await
        .expect("fresh CLI write");
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let cards = Cards::connect_with(&local.client())
        .await
        .expect("handle connects");
    let card = cards
        .get(CardSelector::named(
            CardKind::Prompt,
            "ask-prompt".parse().expect("name"),
        ))
        .await
        .expect("fresh client read");
    assert_eq!(card.metadata.name.as_str(), "ask-prompt");
    assert_eq!(
        fs::metadata(local.home.path().join("wyrd/credentials.toml"))
            .expect("credential file")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let output = local.stop("-INT").await;
    assert_eq!(
        output.trim(),
        serde_json::to_string(&ready).expect("readiness serializes"),
        "JSON mode writes only its readiness line to stdout and nothing to stderr"
    );
    let diagnostics = fs::read_to_string(&log).expect("diagnostic log");
    assert!(diagnostics.contains("Migrating the installed Wyrd server"));
    assert!(diagnostics.contains("Local startup stopped"));
    assert!(!diagnostics.contains("wyrd_sk_") && !diagnostics.contains(local.dsn.expose_secret()));
}

/// Decode a JSON-mode `wyrd init` refusal: nonzero exit, empty stdout, and
/// one `WYRD_CLI_503_SERVER_DEV` document as the whole of stderr.
///
/// # Panics
/// Panics when the run succeeded, wrote stdout, or stderr is not that one
/// document.
fn json_failure(output: &std::process::Output) -> serde_json::Value {
    assert_eq!(output.status.code(), Some(69));
    assert!(output.stdout.is_empty(), "a refusal prints no result");
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap_or_else(|_| {
        panic!(
            "stderr is one error document: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(error["code"], "WYRD_CLI_503_SERVER_DEV");
    error
}

/// Reruns retain the active release and key; a failed one-time save does not
/// turn a retry into another issuance. Missing input, a non-loopback public
/// gRPC bind, a missing or incompatible system Node, an active release
/// without the production UI (as an incomplete installation to remove, never
/// reactivated by reinstalling), and an occupied UI listener are refused
/// before setup, and an explicit host selected on a later start is still
/// connected. Another database whose server rejects the saved key, and a configuration directory selecting a remote server
/// with or without a key, are refused without changing saved files or
/// creating a tenant, and the saved deployment then resumes. A same-origin
/// key with no saved `[dev]` tenant is refused before startup even with real
/// platform authority, and a valid same-origin, same-slug login from another
/// deployment never stands in for the saved key when its database is
/// selected.
///
/// # Panics
/// Panics when a retry changes persisted identity or exposes credentials.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches the built server and production UI; run via `mise run test:local-dev:journey`"]
async fn init_repeat_and_partial_failure_preserve_state() {
    let mut local = LocalDev::new().await;
    let current = local.home.path().join("wyrd/server/current");
    let retained = fs::read_link(&current).expect("retained installation");
    fs::remove_file(&current).expect("first-use installation fixture");
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("local download proxy");
    let downloading = local
        .command()
        .env(
            "HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().expect("proxy address")),
        )
        .env("NO_PROXY", "")
        .args(["init", "--tenant", "local"])
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("first-use download");
    let (_stalled, _) = tokio::time::timeout(Duration::from_secs(15), proxy.accept())
        .await
        .expect("download reaches only the local proxy")
        .expect("proxy accepts download");
    assert!(
        Command::new("kill")
            .args([
                "-INT",
                &downloading.id().expect("downloading CLI").to_string()
            ])
            .status()
            .await
            .expect("interrupt first-use download")
            .success()
    );
    let interrupted = tokio::time::timeout(Duration::from_secs(15), downloading.wait_with_output())
        .await
        .expect("download cancellation settles")
        .expect("download CLI reaped");
    assert_eq!(interrupted.status.code(), Some(130));
    assert!(String::from_utf8_lossy(&interrupted.stderr).contains("Local installation stopped"));
    assert!(!local.home.path().join("wyrd/credentials.toml").exists());
    symlink(&retained, &current).expect("restore retained installation");
    let missing = local
        .command()
        .env_remove("WYRD_DATABASE_URL")
        .args(["init", "--tenant", "local"])
        .output()
        .await
        .expect("missing input");
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("WYRD_DATABASE_URL"));
    let exposed = local
        .command()
        .env("WYRD_GRPC_BIND", "0.0.0.0:50051")
        .args(["init", "--tenant", "local"])
        .output()
        .await
        .expect("non-loopback gRPC input");
    assert!(!exposed.status.success());
    let errors = String::from_utf8_lossy(&exposed.stderr);
    assert!(errors.contains("WYRD_GRPC_BIND"), "{errors}");
    assert!(!errors.contains("wyrd_sk_") && !errors.contains("wyrd_global_"));
    assert!(!local.home.path().join("wyrd/credentials.toml").exists());
    let mut restricted =
        url::Url::parse(&std::env::var("WYRD_DATABASE_URL").expect("managed tenant URL"))
            .expect("tenant URL");
    restricted.set_path(
        url::Url::parse(local.dsn.expose_secret())
            .expect("fixture URL")
            .path(),
    );
    let refused = local
        .command()
        .env("WYRD_DATABASE_URL", restricted.as_str())
        .args(["init", "--tenant", "local"])
        .output()
        .await
        .expect("restricted migration");
    assert!(!refused.status.success());
    let errors = String::from_utf8_lossy(&refused.stderr);
    assert!(errors.contains("migration"), "{errors}");
    assert!(
        !errors.contains(restricted.as_str()),
        "database credential remains redacted"
    );
    let hardened = local
        .command()
        .env("APP_ENV", "production")
        .env_remove("WYRD_SIGNING_KEY_FILE")
        .env_remove("WYRD_SIGNING_KEY_PEM")
        .args(["init", "--tenant", "local"])
        .output()
        .await
        .expect("hardened startup");
    assert!(!hardened.status.success());
    let errors = String::from_utf8_lossy(&hardened.stderr);
    assert!(errors.contains("readiness"), "{errors}");
    assert!(TcpListener::bind(&local.bind).is_ok());

    // A genuinely Node-free PATH (no `node` executable anywhere on PATH) has zero
    // effect on `wyrd init`, and a real unembedded `wyrd-server` active binary is
    // refused as incomplete before migration while leaving recovery intact.
    let node_free = node_free_path();
    let unembedded_bin =
        std::path::PathBuf::from(std::env::var("WYRD_TEST_UNEMBEDDED_SERVER_BIN").expect(
            "WYRD_TEST_UNEMBEDDED_SERVER_BIN must point to a real unembedded wyrd-server binary",
        ));
    assert!(
        unembedded_bin.is_file(),
        "real unembedded wyrd-server binary missing at {}",
        unembedded_bin.display()
    );

    let active_bin = local.home.path().join("wyrd/server/current/wyrd-server");
    let backup_bin = local
        .home
        .path()
        .join("wyrd/server/embedded-backup-wyrd-server");
    fs::rename(&active_bin, &backup_bin).expect("move active embedded binary aside");
    fs::copy(&unembedded_bin, &active_bin).expect("place real unembedded binary");
    fs::set_permissions(&active_bin, fs::Permissions::from_mode(0o755)).expect("executable");
    let unembedded_refused = local
        .command()
        .env("PATH", &node_free)
        .args(["init", "--tenant", "local"])
        .output()
        .await
        .expect("unembedded active binary");
    assert!(!unembedded_refused.status.success());
    assert!(
        String::from_utf8_lossy(&unembedded_refused.stderr)
            .contains("WYRD_CLI_409_SERVER_INSTALL_INCOMPLETE"),
        "{}",
        String::from_utf8_lossy(&unembedded_refused.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&unembedded_refused.stdout).contains("Migrating"),
        "refused before migration"
    );
    fs::remove_file(&active_bin).expect("remove real unembedded binary");
    fs::rename(&backup_bin, &active_bin).expect("restore real embedded binary");

    // A rejected signed upgrade carrying the REAL unembedded wyrd-server binary leaves
    // `current` pointing at the previous real installation, which still starts and serves
    // the console on a genuinely Node-free PATH.
    {
        use ed25519_dalek::{Signer as _, SigningKey};
        use sha2::{Digest as _, Sha256};
        use wiremock::matchers::{method, path as wm_path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use wyrd_cli::server::ServerInstaller;

        let target = host_target();
        let mut next_ver = semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("pkg version");
        next_ver.patch += 1;
        let tag = format!("v{next_ver}");
        let bundle_name = format!("wyrd-server-{target}.tar.gz");
        let bytes = pack_real_server_bundle(&unembedded_bin);
        let sums = format!("{:x}  {bundle_name}\n", Sha256::digest(&bytes)).into_bytes();
        let signing_key = SigningKey::from_bytes(&[9; 32]);
        let sig = signing_key.sign(&sums).to_bytes().to_vec();

        let mock = MockServer::start().await;
        for (name, body) in [
            (bundle_name.as_str(), bytes),
            ("checksums.txt", sums),
            ("checksums.txt.sig", sig),
        ] {
            Mock::given(method("GET"))
                .and(wm_path(format!("/dl/{name}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
                .mount(&mock)
                .await;
        }
        Mock::given(method("GET"))
            .and(wm_path("/releases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "tag_name": tag,
                "draft": false,
                "prerelease": false,
                "assets": [
                    { "name": bundle_name, "browser_download_url": format!("{}/dl/{bundle_name}", mock.uri()) },
                    { "name": "checksums.txt", "browser_download_url": format!("{}/dl/checksums.txt", mock.uri()) },
                    { "name": "checksums.txt.sig", "browser_download_url": format!("{}/dl/checksums.txt.sig", mock.uri()) }
                ]
            }])))
            .mount(&mock)
            .await;

        let installer = ServerInstaller::new(
            url::Url::parse(&format!("{}/releases", mock.uri())).expect("mock url"),
            signing_key.verifying_key(),
            local.home.path().join("wyrd/server"),
            semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("cli version"),
            target,
        )
        .expect("installer");
        let rejected = installer
            .install()
            .await
            .expect_err("unembedded signed upgrade must be rejected");
        assert_eq!(rejected.code(), "WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED");
        assert_eq!(
            fs::read_link(&current).expect("current unchanged"),
            retained
        );
    }

    assert!(!local.home.path().join("wyrd/credentials.toml").exists());
    assert!(TcpListener::bind(&local.bind).is_ok());
    let mut start_without_node = local.command();
    start_without_node
        .env("PATH", &node_free)
        .args(["init", "--tenant", "local"]);
    local.start_with(start_without_node).await;
    local.sign_in_through_ui().await;
    local.stop("-INT").await;
    let credentials = local.home.path().join("wyrd/credentials.toml");
    let key = fs::read_to_string(&credentials).expect("first key");
    let config = local.home.path().join("wyrd/config.toml");
    let original = fs::read_to_string(&config).expect("first config");
    fs::write(&config, format!("# retained local settings\n{original}"))
        .expect("unrelated comment");
    let installed = fs::read_link(local.home.path().join("wyrd/server/current")).expect("release");
    let codex = local.home.path().join(".codex");
    fs::create_dir_all(&codex).expect("later detected host");
    local.start(&["codex"]).await;
    local.stop("-TERM").await;
    assert!(
        fs::read_to_string(codex.join("config.toml"))
            .expect("explicit host on a later start")
            .contains(&format!("http://{}", local.bind))
    );
    assert_eq!(fs::read_to_string(&credentials).expect("retained key"), key);
    assert!(
        fs::read_to_string(&config)
            .expect("retained config")
            .contains("# retained local settings")
    );
    assert_eq!(
        fs::read_link(local.home.path().join("wyrd/server/current")).expect("retained release"),
        installed
    );

    // A same-origin key with no saved [dev] tenant is not this local
    // deployment's selection: requesting another tenant, with or without real
    // platform authority, is refused before startup and changes nothing.
    let recovered = Command::new(local.home.path().join("wyrd/server/current/wyrd-server"))
        .arg("recover-root")
        .env("WYRD_DATABASE_URL", local.dsn.expose_secret())
        .env_remove("WYRD_PLATFORM_DATABASE_URL")
        .env("APP_ENV", "development")
        .output()
        .await
        .expect("platform authority");
    assert!(
        recovered.status.success(),
        "platform recovery: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    let authority = String::from_utf8(recovered.stdout)
        .expect("UTF-8 recovery")
        .lines()
        .find(|line| line.starts_with("wyrd_global_"))
        .expect("platform credential")
        .to_owned();
    let settings = fs::read_to_string(&config).expect("saved settings");
    let mut unselected: toml_edit::DocumentMut = settings.parse().expect("saved settings parse");
    unselected.remove("dev").expect("saved dev section");
    fs::write(&config, unselected.to_string()).expect("unselected key");
    let unselected = (
        fs::read(&credentials).expect("key"),
        fs::read(&config).expect("config"),
    );
    for platform in [None, Some(authority.as_str())] {
        let mut command = local.command();
        if let Some(platform) = platform {
            command.env("WYRD_PLATFORM_CREDENTIAL", platform);
        }
        let refused = command
            .args(["init", "--tenant", "another", "--non-interactive"])
            .output()
            .await
            .expect("unselected key");
        let errors = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success(), "{errors}");
        assert!(errors.contains("not created by local setup"), "{errors}");
        assert!(!errors.contains("wyrd_global_") && !errors.contains("wyrd_sk_"));
        assert_eq!(
            (
                fs::read(&credentials).expect("key"),
                fs::read(&config).expect("config")
            ),
            unselected,
            "the unselected key and settings are byte-preserved"
        );
        assert!(TcpListener::bind(&local.bind).is_ok(), "nothing started");
    }
    assert!(
        !tenant_slugs(&local.dsn)
            .await
            .contains(&"another".to_owned()),
        "no other tenant or key was issued"
    );
    fs::write(&config, &settings).expect("restore the dev selection");

    // A valid login for this origin and tenant slug from another deployment
    // cannot stand in for the saved key when its database is selected: only
    // the exact saved key is proven, and refusal precedes every write.
    let signing = wyrd_testing::keys::oracle_peer_signing_key_pem();
    let mut elsewhere = LocalDev::new().await;
    elsewhere.bind.clone_from(&local.bind);
    elsewhere.grpc.clone_from(&local.grpc);
    elsewhere.peer.clone_from(&local.peer);
    let mut command = elsewhere.command();
    command
        .env("WYRD_SIGNING_KEY_PEM", signing.expose_secret())
        .args(["init", "--tenant", "local"]);
    elsewhere.start_with(command).await;
    let token = elsewhere
        .client()
        .access_token()
        .await
        .expect("the other deployment's session");
    elsewhere.stop("-INT").await;
    let logins = SavedLogins::at(local.home.path().join("wyrd"));
    let origin = canonical_origin(&format!("http://{}", local.bind)).expect("origin");
    let slug: TenantSlug = "local".parse().expect("slug");
    logins
        .save(
            SavedLogin::from_token(
                origin.clone(),
                slug.clone(),
                TokenResponse {
                    access_token: token,
                    token_type: TokenType::Bearer,
                    expires_in: 3600,
                    refresh_token: Some(SecretBearer::new("unused-refresh".to_owned())),
                    issued_token_type: None,
                    tenant: Some(slug.clone()),
                },
            )
            .expect("login record"),
        )
        .expect("competing login");
    let masked_files = (
        fs::read(&credentials).expect("key"),
        fs::read(&config).expect("config"),
    );
    let data = elsewhere.home.path().join("wyrd/server/data");
    let masked = local
        .command()
        .env("WYRD_DATABASE_URL", elsewhere.dsn.expose_secret())
        .env("WYRD_SIGNING_KEY_PEM", signing.expose_secret())
        .env(
            "WYRD_STORAGE_URL",
            url::Url::from_file_path(data.join("storage"))
                .expect("absolute")
                .as_str(),
        )
        .env("WYRD_BIFROST_DATA_DIR", data.join("bifrost"))
        .args(["init", "--non-interactive"])
        .output()
        .await
        .expect("login-masked key");
    let errors = String::from_utf8_lossy(&masked.stderr);
    assert!(!masked.status.success(), "{errors}");
    assert!(errors.contains("does not accept the saved key"), "{errors}");
    assert_eq!(
        (
            fs::read(&credentials).expect("key"),
            fs::read(&config).expect("config")
        ),
        masked_files,
        "a competing login never lets setup replace saved settings"
    );
    assert!(
        TcpListener::bind(&local.bind).is_ok(),
        "refusal settles the server"
    );
    logins
        .remove(&origin, &slug)
        .expect("competing login removed");

    // Selecting another database with the same tenant slug is refused once
    // its server rejects the saved key: the saved files are untouched, no
    // tenant is created there, and the saved deployment then resumes.
    let other = UnmigratedDatabase::create()
        .await
        .expect("second managed database");
    let other_dsn = other.url().expect("second database URL");
    let saved_files = (
        fs::read(&credentials).expect("key"),
        fs::read(&config).expect("config"),
    );
    let switched = local
        .command()
        .env("WYRD_DATABASE_URL", other_dsn.expose_secret())
        .args(["init", "--non-interactive"])
        .output()
        .await
        .expect("another database");
    let errors = String::from_utf8_lossy(&switched.stderr);
    assert!(!switched.status.success(), "{errors}");
    assert!(errors.contains("does not accept the saved key"), "{errors}");
    let secret = GlobalConfig::local_api_key(&local.environment())
        .expect("protected key")
        .expect("key saved");
    assert!(
        !format!("{}{errors}", String::from_utf8_lossy(&switched.stdout))
            .contains(secret.expose_secret()),
        "the refused key is never printed"
    );
    assert_eq!(
        (
            fs::read(&credentials).expect("key"),
            fs::read(&config).expect("config")
        ),
        saved_files,
        "the saved deployment's files are unchanged"
    );
    assert!(
        TcpListener::bind(&local.bind).is_ok(),
        "refusal settles the server"
    );
    assert!(
        !tenant_slugs(&other_dsn).await.contains(&"local".to_owned()),
        "no tenant or key was issued in the other database"
    );
    local.start(&[]).await;
    local.stop("-INT").await;
    assert_eq!(fs::read(&credentials).expect("key"), saved_files.0);

    // A configuration directory that selects another server, with or without
    // a saved key and with no local deployment, is refused before anything.
    for key in [None, Some("wyrd_sk_remote_unrelated")] {
        let remote = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("remote config home");
        let remote_config = remote.path().join("config.toml");
        fs::write(
            &remote_config,
            "[client]\nhttp_url = \"https://wyrd.example.com\"\n",
        )
        .expect("remote selection");
        fs::set_permissions(&remote_config, fs::Permissions::from_mode(0o600))
            .expect("protected config");
        if let Some(key) = key {
            let remote_key = remote.path().join("credentials.toml");
            fs::write(&remote_key, format!("[default]\napi_key = \"{key}\"\n"))
                .expect("remote key");
            fs::set_permissions(&remote_key, fs::Permissions::from_mode(0o600))
                .expect("protected key");
        }
        let before: Vec<_> = fs::read_dir(remote.path())
            .expect("remote files")
            .map(|entry| {
                let path = entry.expect("entry").path();
                (path.clone(), fs::read(path).expect("remote file"))
            })
            .collect();
        let refused = local
            .command()
            .env("WYRD_CONFIG_HOME", remote.path())
            .args(["init", "--tenant", "local", "--non-interactive"])
            .output()
            .await
            .expect("remote selection");
        let errors = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success(), "{errors}");
        assert!(errors.contains("selects another Wyrd server"), "{errors}");
        let after: Vec<_> = fs::read_dir(remote.path())
            .expect("remote files")
            .map(|entry| {
                let path = entry.expect("entry").path();
                (path.clone(), fs::read(path).expect("remote file"))
            })
            .collect();
        assert_eq!(after, before, "the remote selection is byte-preserved");
    }

    let partial = LocalDev::new().await;
    let directory = partial.home.path().join("wyrd");
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555))
        .expect("read-only directory");
    let failed = partial
        .command()
        .args(["init", "--tenant", "local"])
        .output()
        .await
        .expect("failed one-time persistence");
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).expect("restore directory");
    assert!(!failed.status.success());
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(output.contains("local persistence"), "{output}");
    assert!(output.contains("No tenant key has been issued"), "{output}");
    assert!(!output.contains("wyrd_sk_") && !output.contains("wyrd_global_"));
    assert!(!directory.join("credentials.toml").exists());
    assert!(
        TcpListener::bind(&partial.bind).is_ok(),
        "failure settles the server"
    );
    let mut partial = partial;
    partial.start(&[]).await;
    partial.stop("-INT").await;
    let credentials = directory.join("credentials.toml");
    let mut lost = fs::read_to_string(&credentials).expect("saved key");
    let saved = GlobalConfig::local_api_key(&partial.environment())
        .expect("protected")
        .expect("key");
    lost = lost.replace(saved.expose_secret(), "");
    fs::write(&credentials, lost.replace("api_key = \"\"\n", "")).expect("key lost");
    for platform in [None, Some("wyrd_global_unconfirmed")] {
        let mut command = partial.command();
        if let Some(platform) = platform {
            command.env("WYRD_PLATFORM_CREDENTIAL", platform);
        }
        let retried = command
            .args(["init", "--non-interactive"])
            .output()
            .await
            .expect("lost-key retry");
        assert!(!retried.status.success());
        let errors = String::from_utf8_lossy(&retried.stderr);
        assert!(errors.contains("saved credential"), "{errors}");
        assert!(errors.contains("recover-admin"), "{errors}");
        assert!(
            GlobalConfig::local_api_key(&partial.environment())
                .expect("protected")
                .is_none(),
            "an active tenant's key is never reissued without confirmed recovery"
        );
        assert!(
            TcpListener::bind(&partial.bind).is_ok(),
            "failure settles the server"
        );
    }
}

/// A bare unattended restart from another working directory, with no
/// database, listener, storage, or tenant inputs, reuses the saved settings,
/// key, and data. Unattended runs missing inputs list them all before any
/// effect, and conflicting or credential-bearing arguments are refused. A
/// later listener override of the same deployment keeps its key and resaves
/// the endpoint.
///
/// # Panics
/// Panics when the restart changes identity or data, or a refusal has effects.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches the built server and production UI; run via `mise run test:local-dev:journey`"]
async fn init_saved_settings_survive_working_directory_change() {
    let mut local = LocalDev::new().await;
    let fresh = local
        .command()
        .env_remove("WYRD_DATABASE_URL")
        .args(["init", "--non-interactive"])
        .output()
        .await
        .expect("missing inputs");
    assert!(!fresh.status.success());
    let errors = String::from_utf8_lossy(&fresh.stderr);
    assert!(
        errors.contains("WYRD_DATABASE_URL") && errors.contains("--tenant"),
        "{errors}"
    );
    for refused in [
        &[
            "--tenant",
            "local",
            "--storage-url",
            "s3://user:pw@bucket/x",
        ][..],
        &[
            "--tenant",
            "local",
            "--gateway-file",
            "g.json",
            "--skip-gateway",
        ],
    ] {
        let output = local
            .command()
            .args(["init", "--non-interactive"])
            .args(refused)
            .output()
            .await
            .expect("refused input");
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("pw@"));
    }
    assert!(!local.home.path().join("wyrd/credentials.toml").exists());
    assert!(!local.home.path().join("wyrd/server/data").exists());

    local.start(&[]).await;
    let prompt = local.home.path().join("ask-prompt.yaml");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../fixtures/cards/gateway_inference/ask-prompt.yaml"),
        &prompt,
    )
    .expect("prompt fixture");
    let applied = local
        .command()
        .args(["declare", prompt.to_str().expect("UTF-8 prompt")])
        .output()
        .await
        .expect("card write");
    assert!(applied.status.success());
    local.stop("-INT").await;
    let key = GlobalConfig::local_api_key(&local.environment())
        .expect("protected")
        .expect("key");

    let elsewhere = tempfile::tempdir().expect("another working directory");
    let mut command = local.command();
    command
        .current_dir(elsewhere.path())
        .env_remove("WYRD_DATABASE_URL")
        .env_remove("WYRD_SERVER_BIND")
        .env_remove("WYRD_GRPC_BIND")
        .env_remove("WYRD_BIFROST_DATA_DIR")
        .args(["init", "--non-interactive"]);
    local.start_with(command).await;
    let restarted = GlobalConfig::local_api_key(&local.environment())
        .expect("protected")
        .expect("key");
    assert_eq!(restarted.expose_secret(), key.expose_secret());
    let card = Cards::connect_with(&local.client())
        .await
        .expect("handle connects")
        .get(CardSelector::named(
            CardKind::Prompt,
            "ask-prompt".parse().expect("name"),
        ))
        .await
        .expect("data retained across directories");
    assert_eq!(card.metadata.name.as_str(), "ask-prompt");
    assert!(!elsewhere.path().join(".wyrd").exists());
    let output = local.stop("-INT").await;
    assert!(output.contains("[not configured] Gateway: "), "{output}");

    // A listener override of the same deployment is accepted: the saved key
    // authenticates against the newly selected listener, which is resaved.
    local.bind = free_bind();
    let mut moved = local.command();
    moved
        .current_dir(elsewhere.path())
        .env_remove("WYRD_DATABASE_URL")
        .args(["init", "--non-interactive"]);
    local.start_with(moved).await;
    let global = GlobalConfig::load_in(&local.environment()).expect("saved config");
    assert_eq!(
        global.client.http_url,
        Some(format!("http://{}", local.bind))
    );
    assert_eq!(global.dev.bind.as_deref(), Some(local.bind.as_str()));
    assert_eq!(
        GlobalConfig::local_api_key(&local.environment())
            .expect("protected")
            .expect("key")
            .expose_secret(),
        key.expose_secret()
    );
    local.stop("-INT").await;
}

/// The selected host configuration discovers and calls a read tool using
/// the same saved key as fresh clients, with no host-file credential.
///
/// # Panics
/// Panics when host installation, discovery, or the authenticated read fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches the built server and production UI; run via `mise run test:local-dev:journey`"]
async fn init_selected_mcp_host_reads() {
    let mut local = LocalDev::new().await;
    let codex = local.home.path().join(".codex");
    fs::create_dir_all(&codex).expect("detected host");
    fs::write(codex.join("config.toml"), "# retain host settings\n").expect("host config");
    local.start(&["codex"]).await;
    let config = fs::read_to_string(codex.join("config.toml")).expect("selected host config");
    assert!(config.contains("# retain host settings"));
    assert!(config.contains(&format!("http://{}", local.bind)));
    assert!(!config.contains("wyrd_sk_") && !config.contains("wyrd_global_"));
    let endpoint = format!("http://{}", local.bind);
    let (tools, result) =
        list_tables_through_proxy(local.home.path(), &["--server", &endpoint], &[]).await;
    assert!(tools.iter().any(|tool| tool == "bifrost.list_tables"));
    assert_ne!(result.is_error, Some(true));
    local.stop("-INT").await;
}

/// The stand-in coding agent `wyrd init guided` starts: it records its
/// program, arguments, directory, terminal, the Codex configuration it found,
/// and its pid under `WYRD_FAKE_AGENT_DIR`, then announces itself and exits 3
/// (`WYRD_FAKE_AGENT_MODE=exit`), or puts the terminal in raw mode, announces
/// itself once it is raw, and waits as the recorded process.
const FAKE_AGENT: &str = r#"#!/bin/sh
out="$WYRD_FAKE_AGENT_DIR"
basename "$0" > "$out/program"
: > "$out/argv"
for argument in "$@"; do printf '%s\0' "$argument" >> "$out/argv"; done
pwd -P > "$out/cwd"
if [ -t 0 ] && [ -t 1 ]; then echo yes > "$out/tty"; fi
cat "$HOME/.codex/config.toml" > "$out/config" 2>/dev/null
echo $$ > "$out/pid"
if [ "$WYRD_FAKE_AGENT_MODE" = exit ]; then echo "fake agent started"; exit 3; fi
stty raw -echo
echo "fake agent started"
exec sleep 600
"#;

/// A directory holding stand-in agents for `programs`, and a `copilot` whose
/// interpreter is missing so it cannot start, so a `PATH` of it plus the
/// system directories sees no real agent and requires no system Node.
///
/// # Panics
/// Panics when the directory cannot be written.
fn fake_agents(root: &Path, programs: &[&str]) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).expect("fake agent directory");
    let write = |name: &str, body: &str| {
        let path = bin.join(name);
        fs::write(&path, body).expect("fake agent");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("executable");
    };
    for program in programs {
        write(program, FAKE_AGENT);
    }
    write("copilot", "#!/nonexistent/interpreter\n");
    bin
}

/// `wyrd init guided` attached to a pseudo-terminal, as a person runs it:
/// stdin, stdout, and stderr all share the terminal.
pub(crate) struct Guided {
    /// The CLI process.
    child: Child,
    /// The controlling side, where answers are typed.
    controller: fs::File,
    /// The terminal device, kept open to inspect its attributes.
    terminal: fs::File,
    /// Terminal output read off the controlling side.
    output: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    /// Everything printed so far, with `\r\n` folded to `\n`.
    pub(crate) printed: String,
}

impl Guided {
    /// Start `command` on a fresh pseudo-terminal.
    ///
    /// # Panics
    /// Panics when the pseudo-terminal cannot be opened or the CLI cannot start.
    pub(crate) fn spawn(mut command: Command) -> Self {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        use std::io::Read as _;
        use std::os::unix::ffi::OsStrExt as _;

        let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("pty opens");
        grantpt(&controller).expect("pty granted");
        unlockpt(&controller).expect("pty unlocked");
        let name = ptsname(&controller, Vec::new()).expect("pty name");
        let terminal = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(std::ffi::OsStr::from_bytes(name.as_bytes()))
            .expect("pty device opens");
        let stdio = || Stdio::from(terminal.try_clone().expect("pty device shares"));
        let child = command
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio())
            .kill_on_drop(true)
            .spawn()
            .expect("installed CLI starts");
        let controller = fs::File::from(controller);
        let mut reader = controller.try_clone().expect("controller shares");
        let (sender, output) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                if sender.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            controller,
            terminal,
            output,
            printed: String::new(),
        }
    }

    /// Wait until the terminal shows `text`.
    ///
    /// # Panics
    /// Panics when `text` does not appear within the readiness budget.
    pub(crate) async fn expect(&mut self, text: &str) {
        let shown = tokio::time::timeout(Duration::from_secs(150), async {
            while !self.printed.contains(text) {
                let Some(bytes) = self.output.recv().await else {
                    return false;
                };
                self.printed
                    .push_str(&String::from_utf8_lossy(&bytes).replace("\r\n", "\n"));
            }
            true
        })
        .await
        .unwrap_or(false);
        assert!(
            shown,
            "the terminal never showed {text:?}: {}",
            self.printed
        );
    }

    /// Type `line` and Enter.
    ///
    /// # Panics
    /// Panics when the terminal cannot be written.
    fn answer(&mut self, line: &str) {
        use std::io::Write as _;
        writeln!(self.controller, "{line}").expect("answer typed");
    }

    /// Whether the terminal echoes and edits lines, as a shell needs.
    ///
    /// # Panics
    /// Panics when the attributes cannot be read.
    fn usable(&self) -> bool {
        use rustix::termios::LocalModes;
        let modes = rustix::termios::tcgetattr(&self.terminal)
            .expect("terminal attributes")
            .local_modes;
        modes.contains(LocalModes::ECHO | LocalModes::ICANON)
    }

    /// Wait for the CLI to exit and return its exit code.
    ///
    /// # Panics
    /// Panics when the CLI cannot be awaited or runs past its drain budget.
    async fn exit(&mut self) -> Option<i32> {
        tokio::time::timeout(Duration::from_secs(90), self.child.wait())
            .await
            .expect("CLI exits")
            .expect("CLI reaped")
            .code()
    }

    /// Interrupt the CLI as Ctrl-C does and return its exit code.
    ///
    /// # Panics
    /// Panics when the CLI cannot be signalled or awaited.
    pub(crate) async fn interrupt(&mut self) -> Option<i32> {
        let pid = self.child.id().expect("live CLI");
        assert!(
            Command::new("kill")
                .args(["-INT", &pid.to_string()])
                .status()
                .await
                .expect("kill runs")
                .success()
        );
        self.exit().await
    }
}

/// Whether process `pid` still exists.
///
/// # Panics
/// Panics when `kill` cannot run.
async fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .await
        .expect("kill runs")
        .success()
}

/// Whether `endpoint` answers readiness.
async fn serving(endpoint: &str) -> bool {
    reqwest::get(format!("{endpoint}/readyz"))
        .await
        .is_ok_and(|response| response.status().is_success())
}

/// Guided handoff around the unchanged bootstrap: a text run with explicit
/// hosts prints a literal launch command for each connected host, then
/// serves until interrupted without starting any agent, even one installed. A JSON restart carries the same release prompt as
/// `setup_prompt`, and an authenticated host reads byte-identical text from
/// the MCP `setup` prompt through the installed proxy, which refuses other
/// names and arguments.
///
/// First use on a terminal creates the tenant's `admin` User with a generated
/// password shown once, only on that terminal, beside its UI sign-in page;
/// the password signs in through the production UI. A rerun discloses
/// nothing and leaves that password working.
///
/// # Panics
/// Panics when the disclosure is missing, repeated, or the password does
/// not sign in through the UI before and after the rerun.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches the built server and embedded SPA; run via `mise run test:local-dev:journey`"]
async fn init_first_use_discloses_admin_password_once() {
    let local = LocalDev::new().await;
    let node_free = node_free_path();
    let init = || {
        let mut command = local.command();
        command
            .env("PATH", &node_free)
            .args(["init", "--tenant", "local", "--non-interactive"]);
        Guided::spawn(command)
    };
    let mut first = init();
    first.expect("Local Wyrd ready at ").await;
    let shown = |label: &str| {
        first
            .printed
            .lines()
            .find_map(|line| line.trim().strip_prefix(label))
            .map(str::to_owned)
    };
    assert_eq!(shown("username: ").as_deref(), Some("admin"));
    let password = shown("password: ").expect("the initial password is shown");
    assert_eq!(
        shown("sign in: "),
        Some(format!("http://{}/t/local/login", local.bind))
    );
    local.sign_in_with_password(&password).await;
    verify_interactive_chromium_entry(&format!("http://{}", local.bind), "admin", &password);
    first.interrupt().await;

    let mut rerun = init();
    rerun.expect("Local Wyrd ready at ").await;
    assert!(
        !rerun.printed.contains("Tenant administrator") && !rerun.printed.contains(&password),
        "a rerun discloses nothing: {}",
        rerun.printed
    );
    local.sign_in_with_password(&password).await;
    rerun.interrupt().await;
}

/// Host target triple matching `ServerInstaller` asset naming.
fn host_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        _ => "x86_64-unknown-linux-gnu",
    }
}

/// Construct a `PATH` containing no `node` executable anywhere on its search
/// entries, asserting `Command::new("node")` fails with `ErrorKind::NotFound`.
///
/// # Panics
/// Panics if `PATH` cannot be joined or if `node` still resolves on the result.
fn node_free_path() -> std::ffi::OsString {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let kept: Vec<std::path::PathBuf> = std::env::split_paths(&current)
        .filter(|dir| !dir.join("node").exists())
        .collect();
    let joined = std::env::join_paths(&kept).expect("join node-free PATH");
    let probe = std::process::Command::new("node")
        .env("PATH", &joined)
        .arg("--version")
        .status();
    assert!(
        matches!(probe, Err(ref err) if err.kind() == std::io::ErrorKind::NotFound),
        "node_free_path must exclude node completely; probe returned {probe:?}"
    );
    joined
}

/// Cached fast-compressed signed bundle bytes for the compiled embedded `wyrd-server`.
static REAL_EMBEDDED_BUNDLE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

/// Pack `binary` into a fast-compressed `.tar.gz` bundle matching release layout.
fn pack_real_server_bundle(binary: &Path) -> Vec<u8> {
    let work = tempfile::tempdir().expect("real install bundle scratch");
    let content = work.path().join("content");
    fs::create_dir_all(&content).expect("content dir");
    let staged = content.join("wyrd-server");
    fs::copy(binary, &staged).expect("copy real wyrd-server binary");
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).expect("exec mode");
    let archive = work.path().join("bundle.tar.gz");
    let status = std::process::Command::new("tar")
        .env("GZIP", "-1")
        .args(["-czf"])
        .arg(&archive)
        .args(["-C"])
        .arg(&content)
        .arg(".")
        .status()
        .expect("tar packs real wyrd-server");
    assert!(status.success(), "tar failed packing real wyrd-server");
    fs::read(&archive).expect("bundle bytes")
}

/// Install the real compiled `binary` into `root` through `ServerInstaller`
/// from a signed mock release bundle (matching production installation).
///
/// # Panics
/// Panics if archiving, signing, serving, or installing the bundle fails.
async fn install_real_server_bundle(root: &Path, binary: &Path, version: &str) {
    use ed25519_dalek::{Signer as _, SigningKey};
    use sha2::{Digest as _, Sha256};
    use wiremock::matchers::{method, path as wm_path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_cli::server::ServerInstaller;

    let target = host_target();
    let bundle_name = format!("wyrd-server-{target}.tar.gz");
    let bytes = REAL_EMBEDDED_BUNDLE
        .get_or_init(|| pack_real_server_bundle(binary))
        .clone();
    let sums = format!("{:x}  {bundle_name}\n", Sha256::digest(&bytes)).into_bytes();
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let sig = signing_key.sign(&sums).to_bytes().to_vec();

    let mock = MockServer::start().await;
    for (name, body) in [
        (bundle_name.as_str(), bytes),
        ("checksums.txt", sums),
        ("checksums.txt.sig", sig),
    ] {
        Mock::given(method("GET"))
            .and(wm_path(format!("/dl/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&mock)
            .await;
    }
    Mock::given(method("GET"))
        .and(wm_path("/releases"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "tag_name": format!("v{version}"),
            "draft": false,
            "prerelease": false,
            "assets": [
                { "name": bundle_name, "browser_download_url": format!("{}/dl/{bundle_name}", mock.uri()) },
                { "name": "checksums.txt", "browser_download_url": format!("{}/dl/checksums.txt", mock.uri()) },
                { "name": "checksums.txt.sig", "browser_download_url": format!("{}/dl/checksums.txt.sig", mock.uri()) }
            ]
        }])))
        .mount(&mock)
        .await;

    let installer = ServerInstaller::new(
        url::Url::parse(&format!("{}/releases", mock.uri())).expect("mock url"),
        signing_key.verifying_key(),
        root.to_path_buf(),
        semver::Version::parse(version).expect("version"),
        target,
    )
    .expect("real installer");
    installer
        .install()
        .await
        .expect("real embedded wyrd-server bundle installs");
}

/// Drive real headless Chromium interactively against the installed local
/// server started on a Node-free PATH: open `/t/local/login`, sign in with
/// `username`/`password`, verify `/t/local/settings/account` loads and reloads,
/// and sign out cleanly.
///
/// # Panics
/// Panics if Playwright/Chromium fails or any interactive assertion fails.
fn verify_interactive_chromium_entry(origin: &str, username: &str, password: &str) {
    let ui_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../wyrd-server/wyrd-ui");
    let script = r"
import { chromium } from 'playwright';
const [origin, username, password] = process.argv.slice(1);
const browser = await chromium.launch({ headless: true });
const context = await browser.newContext();
const page = await context.newPage();
try {
  await page.goto(`${origin}/t/local/login`, { waitUntil: 'networkidle' });
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password').fill(password);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await page.waitForFunction(() => window.location.pathname === '/t/local', { timeout: 15000 });
  await page.goto(`${origin}/t/local/settings/account`, { waitUntil: 'networkidle' });
  await page.getByTestId('profile').waitFor({ timeout: 15000 });
  const profileText = await page.getByTestId('profile').innerText();
  if (!profileText.includes(username)) throw new Error(`missing username in profile: ${profileText}`);
  await page.reload({ waitUntil: 'networkidle' });
  await page.getByTestId('profile').waitFor({ timeout: 15000 });
  await page.getByRole('region', { name: 'Session' }).getByRole('button', { name: 'Sign out', exact: true }).click();
  await page.waitForFunction(() => window.location.pathname === '/t/local/login', { timeout: 15000 });
} finally {
  await browser.close();
}
";
    let output = std::process::Command::new("node")
        .current_dir(&ui_dir)
        .args([
            "--input-type=module",
            "-e",
            script,
            origin,
            username,
            password,
        ])
        .output()
        .expect("run Playwright Chromium interactive check");
    assert!(
        output.status.success(),
        "interactive Chromium entry failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// `wyrd init guided` on a terminal starts only the chosen installed agent,
/// after readiness and its MCP connection, in the project directory with
/// the literal prompt and the terminal. More than one `--host`, a missing
/// program, or a failed connection refuses without starting any agent. An
/// agent that exits or cannot start leaves Wyrd serving; interruption and an
/// unexpected server exit stop the agent Wyrd started, settle the server and
/// UI, and leave the terminal usable.
///
/// # Panics
/// Panics when bootstrap fails, any surface's prompt differs, a launch
/// command does not preserve the prompt, a refused prompt read succeeds, or
/// guided setup starts, keeps, or substitutes an agent other than described.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches the built server and production UI; run via `mise run test:local-dev:journey`"]
async fn guided_init_lifecycle_and_prompt() {
    let prompt = wyrd_spec::mcp::setup_prompt(env!("CARGO_PKG_VERSION"));
    let mut local = LocalDev::new().await;
    for host in [".codex", ".claude", ".cursor", ".copilot"] {
        fs::create_dir_all(local.home.path().join(host)).expect("detected host");
    }
    let bin = fake_agents(local.home.path(), &["codex", "claude", "pi"]);
    let path = std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
        .expect("PATH");
    let marks = local.home.path().join("agent");
    let project = local.home.path().join("project");
    fs::create_dir_all(&marks).expect("agent records");
    fs::create_dir_all(&project).expect("project directory");
    let mut ordinary = local.command();
    ordinary
        .env("PATH", &path)
        .env("WYRD_FAKE_AGENT_DIR", &marks)
        .args(["init", "--tenant", "local"]);
    for host in ["codex", "claude-code", "cursor"] {
        ordinary.args(["--host", host]);
    }
    local.start_with(ordinary).await;
    let printed = local.stop("-INT").await;
    assert!(!marks.join("pid").exists(), "ordinary init starts no agent");
    let literal = prompt.replace('\'', r"'\''");
    for program in ["codex", "claude", "agent"] {
        assert!(
            printed.contains(&format!("{program} '{literal}'")),
            "{program} launches on the literal prompt: {printed}"
        );
    }

    local.start_json().await;
    let ready = local.ready.clone().expect("readiness result");
    assert_eq!(ready["setup_prompt"], prompt.as_str());
    let endpoint = format!("http://{}", local.bind);
    let mut proxy = Proxy::spawn(local.home.path(), &["--server", &endpoint], &[]);
    let host = ().serve(proxy.stdio()).await.expect("host initializes");
    let listed = host.list_all_prompts().await.expect("prompts list");
    assert_eq!(
        listed
            .iter()
            .map(|listed| listed.name.as_str())
            .collect::<Vec<_>>(),
        ["setup"]
    );
    assert!(listed[0].arguments.as_deref().is_none_or(<[_]>::is_empty));
    let setup = host
        .get_prompt(GetPromptRequestParams::new("setup"))
        .await
        .expect("setup prompt reads");
    let [message] = setup.messages.as_slice() else {
        panic!("one prompt message: {setup:?}");
    };
    assert_eq!(message.role, Role::User);
    let text = message.content.as_text().expect("a text prompt");
    assert_eq!(text.text, prompt);
    assert!(
        setup
            .description
            .is_some_and(|description| description.contains(env!("CARGO_PKG_VERSION")))
    );
    assert!(
        host.get_prompt(GetPromptRequestParams::new("start"))
            .await
            .is_err()
    );
    let mut with_arguments = GetPromptRequestParams::new("setup");
    with_arguments.arguments = Some(serde_json::Map::from_iter([(
        "language".to_owned(),
        json!("rust"),
    )]));
    assert!(host.get_prompt(with_arguments).await.is_err());
    host.cancel().await.expect("host disconnects");
    local.stop("-INT").await;

    let guided = |mode: &str, arguments: &[&str]| {
        for entry in fs::read_dir(&marks).expect("agent records") {
            fs::remove_file(entry.expect("record").path()).expect("record cleared");
        }
        let mut command = local.command();
        command
            .current_dir(&project)
            .env("PATH", &path)
            .env("WYRD_FAKE_AGENT_DIR", &marks)
            .env("WYRD_FAKE_AGENT_MODE", mode)
            .args(["init", "guided", "--tenant", "local"])
            .args(arguments);
        Guided::spawn(command)
    };
    let record = |name: &str| fs::read_to_string(marks.join(name)).expect("agent record");

    // Refusals before any side effect start nothing.
    for (arguments, refusal) in [
        (
            &["--host", "codex", "--host", "claude-code"][..],
            "name at most one --host",
        ),
        (&["--host", "hermes"][..], "program is not on PATH"),
    ] {
        let mut refused = guided("exit", arguments);
        assert_ne!(refused.exit().await, Some(0));
        refused.expect(refusal).await;
        assert!(!marks.join("pid").exists(), "{arguments:?} starts no agent");
    }

    // The named agent starts after readiness and its connection, with the
    // literal prompt, the project directory, and the terminal. Its nonzero
    // exit is reported and Wyrd keeps serving.
    let mut run = guided("exit", &["--host", "codex"]);
    run.expect("fake agent started").await;
    run.expect("exited unsuccessfully").await;
    let ready = run
        .printed
        .find("Local Wyrd ready at")
        .expect("ready first");
    assert!(
        ready
            < run
                .printed
                .find("fake agent started")
                .expect("agent output")
    );
    assert_eq!(record("program").trim(), "codex");
    assert_eq!(record("argv"), format!("{prompt}\0"));
    assert_eq!(
        Path::new(record("cwd").trim()),
        fs::canonicalize(&project).expect("project")
    );
    assert_eq!(record("tty").trim(), "yes");
    assert!(
        record("config").contains(&endpoint),
        "connected before launch"
    );
    assert!(!run.printed.contains("wyrd_sk_") && !run.printed.contains(local.dsn.expose_secret()));
    assert!(
        serving(&endpoint).await,
        "Wyrd keeps serving after the agent exits"
    );
    assert_eq!(run.interrupt().await, Some(130));
    assert!(TcpListener::bind(&local.bind).is_ok());

    // Without --host the user picks one installed agent. Interruption stops
    // it and restores the terminal it left in raw mode.
    let mut run = guided("wait", &[]);
    run.expect("Start which agent on the setup prompt?").await;
    assert!(
        !run.printed.contains("(hermes)"),
        "only installed agents are offered"
    );
    run.answer("1 2");
    run.expect("Enter one number").await;
    run.answer("2");
    run.expect("fake agent started").await;
    assert_eq!(record("program").trim(), "claude");
    let agent = record("pid");
    assert_eq!(run.interrupt().await, Some(130));
    assert!(!alive(&agent).await, "the agent Wyrd started is stopped");
    assert!(run.usable(), "the terminal is usable again");
    assert!(TcpListener::bind(&local.bind).is_ok());

    // A failed connection refuses before starting the agent.
    let mut refused = guided("exit", &["--host", "pi"]);
    assert_ne!(refused.exit().await, Some(0));
    assert!(
        !marks.join("pid").exists(),
        "a failed connection starts no agent"
    );

    // An agent that cannot start is reported, and Wyrd keeps serving.
    let mut run = guided("exit", &["--host", "copilot-cli"]);
    run.expect("could not be started").await;
    assert!(serving(&endpoint).await);
    assert_eq!(run.interrupt().await, Some(130));

    // An unexpected server exit stops the agent and frees the server listener.
    let mut run = guided("wait", &["--host", "codex"]);
    run.expect("fake agent started").await;
    let agent = record("pid");
    let cli = run.child.id().expect("live CLI").to_string();
    let server = Command::new("pgrep")
        .args(["-P", &cli, "-x", "wyrd-server"])
        .output()
        .await
        .expect("pgrep runs");
    let server = String::from_utf8(server.stdout).expect("pid");
    assert!(
        Command::new("kill")
            .args(["-KILL", server.trim()])
            .status()
            .await
            .expect("kill")
            .success()
    );
    assert_ne!(run.exit().await, Some(0));
    assert!(!alive(&agent).await, "the agent Wyrd started is stopped");
    assert!(run.usable(), "the terminal is usable again");
    assert!(
        TcpListener::bind(&local.bind).is_ok(),
        "the server listener is settled"
    );
}

/// Provider key the quickstart form stores and the mock provider demands.
const LOCAL_PROVIDER_KEY: &str = "sk-local-dev-managed-secret";

/// Operator connection bearer token the init journey stores.
const LOCAL_HOOK_TOKEN: &str = "local-dev-operator-hook-token";

/// Every stored secret envelope's magic prefix.
const ENVELOPE_MAGIC: &[u8] = b"WKMS";

/// The stored secret columns of the local tenant's gateway credential and
/// Operator connection, read in an operator session.
///
/// # Panics
/// Panics when the database cannot be reached or either row is absent.
async fn stored_envelopes(dsn: &SecretString) -> (Vec<u8>, Vec<u8>) {
    let pool = sqlx::PgPool::connect(dsn.expose_secret())
        .await
        .expect("deployment database connects");
    let mut operator = pool.begin().await.expect("operator transaction");
    sqlx::query("SELECT set_config('app.operator', 'on', true)")
        .execute(&mut *operator)
        .await
        .expect("operator session");
    let gateway = sqlx::query_scalar(
        "SELECT secret_ciphertext FROM wyrd.gateway_provider_credentials WHERE name = 'local-key'",
    )
    .fetch_one(&mut *operator)
    .await
    .expect("gateway credential row");
    let connection = sqlx::query_scalar(
        "SELECT secret_ciphertext FROM wyrd.operator_connections WHERE name = 'local-hooks'",
    )
    .fetch_one(&mut *operator)
    .await
    .expect("operator connection row");
    drop(operator);
    pool.close().await;
    (gateway, connection)
}

/// A fresh `wyrd init` deployment stores a gateway managed secret and an
/// Operator connection secret with no extra key step, uses the managed
/// secret through the gateway, and keeps both usable after a bare rerun
/// from another working directory. Both rows hold the common stored-secret
/// envelope under the one owner-only key file init generated and reuses;
/// the views stay redacted, the tenant key is unchanged, and no secret
/// reaches any captured output.
///
/// # Panics
/// Panics when setup, a credential, connection, or deployment write, either
/// gateway call, the retained key, the stored envelopes, or a leak check
/// fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches the built server and production UI; run via `mise run test:local-dev:journey`"]
async fn init_keeps_one_stored_secret_key_for_every_owner() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header(
            "authorization",
            format!("Bearer {LOCAL_PROVIDER_KEY}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-local",
            "object": "chat.completion",
            "created": 1,
            "model": "m",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop", "logprobs": null}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .expect(2)
        .mount(&provider)
        .await;

    let mut local = LocalDev::new().await;
    let mut first = local.command();
    first.args(["init", "--tenant", "local"]);
    local.start_with(first).await;
    let key = local.home.path().join("wyrd/server/kms/local");
    let mode = fs::metadata(&key)
        .expect("init keeps a local key")
        .permissions()
        .mode();
    assert_eq!(mode & 0o077, 0, "the local key is owner-only");
    let kept = fs::read(&key).expect("local key");

    let server = format!("http://{}", local.bind);
    let mut printed = String::new();
    for (args, document) in [
        (
            vec!["gateway", "credential", "put", "--file", "-"],
            format!(
                r#"{{"name":"local-key","provider":"local-mock","source":{{"managed_secret":{{"secret":"{LOCAL_PROVIDER_KEY}"}}}}}}"#
            ),
        ),
        (
            vec!["gateway", "deployment", "put", "--file", "-"],
            json!({
                "name": "local-mock",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", provider.uri())}},
                "auth": {"bearer": {"credential": "local-key"}},
                "capabilities": ["chat_completions"],
            })
            .to_string(),
        ),
        (
            vec![
                "operator-connection",
                "create",
                "--body-file",
                "-",
                "--server",
                &server,
            ],
            json!({
                "provider": "http",
                "name": "local-hooks",
                "origin": provider.uri(),
                "auth": {"scheme": "bearer", "token": LOCAL_HOOK_TOKEN},
            })
            .to_string(),
        ),
    ] {
        let output = local.stdin_command(&args, &document).await;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{args:?} failed: {text}");
        printed.push_str(&text);
    }
    let (gateway, connection) = stored_envelopes(&local.dsn).await;
    for (owner, stored) in [("gateway", &gateway), ("operator", &connection)] {
        assert!(
            stored.starts_with(ENVELOPE_MAGIC),
            "{owner}: the row holds the common envelope"
        );
        assert!(
            !String::from_utf8_lossy(stored).contains(LOCAL_PROVIDER_KEY)
                && !String::from_utf8_lossy(stored).contains(LOCAL_HOOK_TOKEN),
            "{owner}: the row discloses no plaintext"
        );
    }
    let credentials = local.home.path().join("wyrd/credentials.toml");
    let saved = fs::read(&credentials).expect("saved credentials");
    let elsewhere = local.home.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).expect("other working directory");

    for run in ["first run", "rerun"] {
        if run == "rerun" {
            let mut bare = local.command();
            bare.current_dir(&elsewhere)
                .args(["init", "--non-interactive"]);
            local.start_with(bare).await;
        }
        let token = local
            .client()
            .access_token()
            .await
            .expect("saved key exchanges");
        let answer = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", local.bind))
            .bearer_auth(token.expose())
            .json(&json!({
                "model": "local-mock/m",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .send()
            .await
            .expect("gateway call sends");
        let status = answer.status();
        let body = answer.text().await.expect("gateway answer");
        assert_eq!(status.as_u16(), 200, "{run}: {body}");
        assert!(body.contains("chatcmpl-local"), "{run}: {body}");
        printed.push_str(&body);
        let listed = local
            .command()
            .args(["operator-connection", "list", "--server", &server])
            .output()
            .await
            .expect("connection list");
        let text = String::from_utf8_lossy(&listed.stdout).into_owned();
        assert!(listed.status.success(), "{run}: {text}");
        assert!(text.contains("local-hooks"), "{run}: {text}");
        printed.push_str(&text);
        let stopped = local.stop("-INT").await;
        if run == "rerun" {
            assert!(
                stopped.contains("[configured] Gateway: local-mock (existing)"),
                "{run}: {stopped}"
            );
        }
        printed.push_str(&stopped);
    }
    assert_eq!(fs::read(&credentials).expect("credentials"), saved);
    assert_eq!(
        fs::read(&key).expect("local key"),
        kept,
        "the rerun reuses the key"
    );
    assert_eq!(
        stored_envelopes(&local.dsn).await,
        (gateway, connection),
        "a rerun rewrites no stored secret"
    );
    let key_text = String::from_utf8_lossy(&kept).trim().to_owned();
    assert!(
        !printed.contains(LOCAL_PROVIDER_KEY)
            && !printed.contains(LOCAL_HOOK_TOKEN)
            && !printed.contains(&key_text),
        "no secret or key reaches CLI, server, or gateway output"
    );
}
