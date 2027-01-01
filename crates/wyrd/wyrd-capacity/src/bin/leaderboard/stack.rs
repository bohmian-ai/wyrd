//! One gateway and every service it requires, deployed from the pinned
//! configuration in `benchmarks/leaderboard/<path>/`, and removed again.
//!
//! Each product's services are one Compose project on the gateway host's
//! own network, so no product pays for Docker's address translation. The
//! shipped `wyrd-server` runs beside its database as a native process.
//! Configuration files name secrets as `${NAME}`; a stack fills them in
//! with the run's synthetic keys in a directory it deletes with the stack.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path as FilePath, PathBuf};
use std::time::Duration;

use arrow::json::LineDelimitedWriter;
use num_traits::ToPrimitive as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::Instant;
use uuid::Uuid;
use wyrd_capacity::release_server::{LocalServer, SERVER_URL, metrics_port};
use wyrd_client::config::ClientConfig;
use wyrd_client::gateway_admin::GatewayCapturePolicyWrite;
use wyrd_client::gateway_credential::CredentialWriter;
use wyrd_client::{Bifrost, Gateway, GlobalConfig, Principals, WyrdClient};
use wyrd_spec::auth::{CreateServicePrincipalRequest, PermissionScope, ScopedRoleAssignment};

use crate::client::Endpoint;
use crate::corpus::{CALLERS, Corpus};
use crate::provider::MODEL;
use crate::record::{Log, Product, caller};
use crate::{Path, Result};

/// Where the product configurations live, under the repository root.
pub const CONFIGURATION: &str = "benchmarks/leaderboard";

/// The shipped server `bench:build:leaderboard` stages.
const WYRD_SERVER: &str = "target/leaderboard/release/wyrd-server";

/// Where filled-in configurations are kept while a stack runs. Docker must
/// be able to mount it, which a VM-backed Docker allows only under the
/// user's home.
const SCRATCH: &str = "target/leaderboard";

/// How long a stack may take to accept calls: one product migrates its
/// database before it does.
const READY_WITHIN: Duration = Duration::from_mins(5);

/// The port of the proxy beside `wyrd-server`, which itself serves
/// plaintext only on loopback.
const WYRD_PORT: u16 = 18_081;

/// The role a Wyrd caller's single grant names.
const WYRD_ROLE: &str = "document_caller";

/// The key `wyrd-server` encrypts the stored provider credential under.
const WRAPPING_KEY: &str = "v1";

/// The Wyrd tenant the run creates.
const WYRD_TENANT: &str = "documents";

/// The administration credential and database password of a stack, and the
/// keys its callers present.
struct Secrets(BTreeMap<String, String>);

impl Secrets {
    /// Fresh synthetic secrets for one stack calling a provider that takes
    /// `provider`.
    fn new(provider: &str) -> Self {
        let key = |prefix: &str| format!("{prefix}{}", Uuid::new_v4().simple());
        let mut secrets = BTreeMap::from([
            ("PROVIDER_KEY".to_owned(), provider.to_owned()),
            ("DATABASE_PASSWORD".to_owned(), key("")),
            ("ADMIN_KEY".to_owned(), key("sk-")),
            // Maxim Bifrost and LiteLLM each require their own prefix.
            ("OUTSIDER".to_owned(), key("sk-bf-")),
        ]);
        for index in 0..CALLERS {
            secrets.insert(format!("CALLER_{index}"), key("sk-bf-"));
        }
        Self(secrets)
    }

    /// The secret `name`.
    ///
    /// # Panics
    ///
    /// Panics for a name [`Self::new`] does not create.
    fn get(&self, name: &str) -> &str {
        &self.0[name]
    }

    /// Each caller's key.
    fn callers(&self) -> Vec<String> {
        (0..CALLERS)
            .map(|index| self.get(&format!("CALLER_{index}")).to_owned())
            .collect()
    }

    /// `text` with every secret blanked.
    fn redact(&self, text: &str) -> String {
        self.0
            .values()
            .fold(text.to_owned(), |text, secret| text.replace(secret, "***"))
    }
}

/// Wyrd's own parts of its stack.
struct Wyrd {
    /// The native server.
    server: LocalServer,
    /// Its administrator's client.
    admin: WyrdClient,
    /// The caller each principal id is.
    principals: BTreeMap<String, String>,
}

/// A deployed gateway.
pub struct Stack {
    /// Which one.
    path: Path,
    /// The repository root.
    root: PathBuf,
    /// The filled-in configuration, deleted with the stack.
    scratch: TempDir,
    /// What its environment and files were filled in with.
    secrets: Secrets,
    /// Values the Compose file reads.
    environment: BTreeMap<String, String>,
    /// The questions, to recognize a body in a log.
    corpus: Corpus,
    /// The native server, when the product is Wyrd.
    wyrd: Option<Wyrd>,
}

/// What `gateway.json` configures Wyrd with, all through its public API.
#[derive(Deserialize)]
struct WyrdConfiguration {
    /// The provider credential and deployment.
    deployments: Value,
    /// The capture policy.
    capture: GatewayCapturePolicyWrite,
    /// The role every caller is granted.
    role: Value,
    /// Where permitted callers hold it.
    caller_scope: PermissionScope,
    /// Where the caller without access holds it.
    outsider_scope: PermissionScope,
}

impl Stack {
    /// A stack for `path` whose gateway calls the provider at
    /// `provider_url` with `credential`. Nothing is started yet, so a
    /// failed or cancelled [`Self::up`] can still be taken
    /// [`down`](Self::down).
    ///
    /// # Errors
    ///
    /// Returns an error when the configuration cannot be read or filled in.
    pub async fn prepare(
        root: &FilePath,
        path: Path,
        provider_url: &str,
        credential: &str,
    ) -> Result<Self> {
        std::fs::create_dir_all(root.join(SCRATCH))?;
        let root = root.canonicalize()?;
        let secrets = Secrets::new(credential);
        let cpus = docker(&["info", "--format", "{{.NCPU}}"]).await?;
        let scratch = tempfile::Builder::new()
            .prefix("configuration-")
            .tempdir_in(root.join(SCRATCH))?;
        let mut environment = secrets.0.clone();
        environment.extend([
            ("PROVIDER_URL".to_owned(), provider_url.to_owned()),
            (
                "GATEWAY_LOOPBACK".to_owned(),
                contained_loopback().to_owned(),
            ),
            ("CPUS".to_owned(), cpus.trim().to_owned()),
            ("REPOSITORY".to_owned(), root.display().to_string()),
            (
                "CONFIG_DIR".to_owned(),
                scratch.path().display().to_string(),
            ),
        ]);
        let stack = Self {
            path,
            root,
            scratch,
            secrets,
            environment,
            corpus: Corpus::new(),
            wyrd: None,
        };
        stack.fill_in()?;
        Ok(stack)
    }

    /// Writes every configuration file but the Compose one to the scratch
    /// directory with its `${NAME}`s replaced.
    ///
    /// # Errors
    ///
    /// Returns an error when a file cannot be read or written.
    fn fill_in(&self) -> Result<()> {
        for (name, text) in self.files()? {
            if name == "compose.yaml" {
                continue;
            }
            let filled = self.environment.iter().fold(text, |text, (name, value)| {
                text.replace(&format!("${{{name}}}"), value)
            });
            std::fs::write(self.scratch.path().join(name), filled)?;
        }
        open_to_containers(self.scratch.path())
    }

    /// The product's committed configuration files by name.
    ///
    /// # Errors
    ///
    /// Returns an error when one cannot be read.
    fn files(&self) -> Result<BTreeMap<String, String>> {
        let directory = self.root.join(CONFIGURATION).join(self.path.id());
        let mut files = BTreeMap::new();
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            files.insert(
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read_to_string(entry.path())?,
            );
        }
        Ok(files)
    }

    /// Starts every service, waits until the gateway takes calls, creates
    /// its callers, and returns where to call it.
    ///
    /// Nothing is undone on the way out: a failed start, or a cancelled one,
    /// can leave containers, volumes, a network and a native server running.
    /// The caller keeps the stack and must take it [`down`](Self::down)
    /// however this ends.
    ///
    /// # Errors
    ///
    /// Returns an error, with every secret blanked, when a service does not
    /// become ready or refuses its configuration.
    pub async fn up(&mut self) -> Result<Endpoint> {
        self.start()
            .await
            .map_err(|error| self.secrets.redact(&error.to_string()).into())
    }

    /// [`Self::up`] before its errors are redacted, leaving the same partial
    /// deployment behind: its message may hold a secret.
    ///
    /// # Errors
    ///
    /// As [`Self::up`].
    async fn start(&mut self) -> Result<Endpoint> {
        self.compose(&["up", "--detach", "--wait", "--quiet-pull"])
            .await?;
        let endpoint = |port: u16, key: [&str; 2], id: &str, model: &str| Endpoint {
            port,
            key_header: key[0].to_owned(),
            key_prefix: key[1].to_owned(),
            id_header: id.to_owned(),
            model: model.to_owned(),
            callers: self.secrets.callers(),
            outsider: self.secrets.get("OUTSIDER").to_owned(),
        };
        let bearer = ["authorization", "Bearer "];
        match self.path {
            Path::Control => Err("the control has no stack".into()),
            Path::Wyrd => self.start_wyrd().await,
            Path::LiteLlm => {
                self.ready(14_000, "/health/readiness", 200).await?;
                self.create_litellm_keys().await?;
                Ok(endpoint(14_000, bearer, "x-litellm-call-id", MODEL))
            }
            Path::MaximBifrost => {
                self.ready(18_080, "/health", 200).await?;
                let model = format!("openai/{MODEL}");
                Ok(endpoint(18_080, bearer, "x-request-id", &model))
            }
            Path::Kong => {
                // Its plugins answer, so its configuration is loaded.
                self.ready(18_000, "/v1/chat/completions", 401).await?;
                Ok(endpoint(18_000, ["x-api-key", ""], "x-request-id", MODEL))
            }
        }
    }

    /// Waits until `GET path` on `port` answers `status`.
    ///
    /// # Errors
    ///
    /// Returns an error with the services' last output when it does not
    /// within [`READY_WITHIN`].
    async fn ready(&self, port: u16, path: &str, status: u16) -> Result<()> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;
        let deadline = Instant::now() + READY_WITHIN;
        while Instant::now() < deadline {
            let answered = http
                .get(format!("http://127.0.0.1:{port}{path}"))
                .send()
                .await;
            if answered.is_ok_and(|response| response.status().as_u16() == status) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let output = self.compose(&["logs", "--tail", "20"]).await?;
        Err(format!("{} never took calls; its last output:\n{output}", self.path).into())
    }

    /// Creates LiteLLM's virtual keys, each restricted to one model.
    ///
    /// # Errors
    ///
    /// Returns an error when the proxy refuses one.
    async fn create_litellm_keys(&self) -> Result<()> {
        let http = reqwest::Client::new();
        let callers = (0..).map(caller).zip(self.secrets.callers());
        let outsider = (
            "outsider".to_owned(),
            self.secrets.get("OUTSIDER").to_owned(),
        );
        for (name, key) in callers.chain([outsider]) {
            let model = if name == "outsider" {
                "other-model"
            } else {
                MODEL
            };
            let response = http
                .post("http://127.0.0.1:14000/key/generate")
                .bearer_auth(self.secrets.get("ADMIN_KEY"))
                .json(&json!({
                    "key": key, "key_alias": name, "user_id": name, "models": [model],
                }))
                .send()
                .await?;
            if !response.status().is_success() {
                return Err(format!("LiteLLM refused a key: {}", response.text().await?).into());
            }
        }
        Ok(())
    }

    /// Migrates and serves the shipped `wyrd-server`, then configures its
    /// gateway through the public API as a tenant administrator does.
    ///
    /// The server is kept in the stack as soon as it runs, so a refused or
    /// cancelled configuration leaves it for [`Self::down`] to stop.
    ///
    /// # Errors
    ///
    /// Returns an error when the server does not start or refuses any part
    /// of the configuration.
    async fn start_wyrd(&mut self) -> Result<Endpoint> {
        let database = |user: &str| {
            let password = self.secrets.get("DATABASE_PASSWORD");
            format!("postgres://{user}:{password}@127.0.0.1:15432/wyrd")
        };
        let (tenant, platform) = (database("wyrd_tenant"), database("wyrd_platform"));
        let keys = self.scratch.path().join("kms");
        write_wrapping_key(&keys)?;
        let server = LocalServer::start(
            &self.root.join(WYRD_SERVER),
            &[WYRD_TENANT],
            &[
                ("WYRD_DATABASE_URL", &tenant),
                ("WYRD_PLATFORM_DATABASE_URL", &platform),
                ("WYRD_KMS_BACKEND", "file"),
                ("WYRD_KMS_KEY_DIR", &keys.display().to_string()),
                ("WYRD_KMS_ACTIVE_KEY", WRAPPING_KEY),
            ],
        )
        .await?;
        let admin = WyrdClient::with_config(ClientConfig {
            credential: Some(SecretString::from(
                server.api_key().expose_secret().to_owned(),
            )),
            ..ClientConfig::from_global_with_overrides(
                &GlobalConfig::default(),
                Some(SERVER_URL),
                None,
            )
        })?;
        // Kept first, so a refused configuration still stops the server.
        let wyrd = self.wyrd.insert(Wyrd {
            server,
            admin: admin.clone(),
            principals: BTreeMap::new(),
        });
        let configuration: WyrdConfiguration = serde_json::from_str(&std::fs::read_to_string(
            self.scratch.path().join("gateway.json"),
        )?)?;
        CredentialWriter::new(admin.clone())
            .apply_deployments(&serde_json::from_value(configuration.deployments)?)
            .await?;
        Gateway::connect_with(&admin)
            .await?
            .put_capture_policy(&configuration.capture)
            .await?;
        let principals = Principals::connect_with(&admin).await?;
        principals
            .put_role(WYRD_ROLE, &serde_json::from_value(configuration.role)?)
            .await?;
        let mut keys = Vec::with_capacity(CALLERS + 1);
        let callers = (0..CALLERS).map(|index| (caller(index), configuration.caller_scope.clone()));
        for (name, scope) in
            callers.chain([("outsider".to_owned(), configuration.outsider_scope.clone())])
        {
            let created = principals
                .create_service_principal(&CreateServicePrincipalRequest {
                    name: name.clone(),
                    assignments: vec![ScopedRoleAssignment {
                        role: WYRD_ROLE.to_owned(),
                        scope,
                    }],
                    description: None,
                    workload_restriction: None,
                })
                .await?;
            wyrd.principals
                .insert(created.principal_id.to_string(), name);
            keys.push(created.credential.expose().to_owned());
        }
        for (index, key) in keys.iter().take(CALLERS).enumerate() {
            self.secrets
                .0
                .insert(format!("CALLER_{index}"), key.clone());
        }
        let outsider = keys.pop().ok_or("no outsider key")?;
        self.secrets
            .0
            .insert("OUTSIDER".to_owned(), outsider.clone());
        Ok(Endpoint {
            port: WYRD_PORT,
            key_header: "authorization".to_owned(),
            key_prefix: "Bearer ".to_owned(),
            id_header: "wyrd-request-id".to_owned(),
            model: format!("documents/{MODEL}"),
            callers: keys,
            outsider,
        })
    }

    /// What is deployed, from the committed configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the configuration or the server binary cannot
    /// be read.
    pub async fn product(&self) -> Result<Product> {
        let files = self.files()?;
        let images = self.compose(&["config", "--format", "json"]).await?;
        let images: Value = serde_json::from_str(&images)?;
        let mut services: BTreeMap<String, String> = images["services"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, service)| {
                let image = service["image"].as_str().unwrap_or_default();
                (name.clone(), image.to_owned())
            })
            .collect();
        let version = if self.path == Path::Wyrd {
            let binary = self.root.join(WYRD_SERVER);
            let printed = Command::new(&binary).arg("--version").output().await?;
            services.insert("wyrd-server (native)".to_owned(), sha256_file(&binary)?);
            String::from_utf8_lossy(&printed.stdout).trim().to_owned()
        } else {
            let tagged = services.get("gateway").map_or("", String::as_str);
            tagged.split('@').next().unwrap_or_default().to_owned()
        };
        Ok(Product {
            version,
            services,
            configuration: files
                .iter()
                .map(|(name, text)| (name.clone(), hex::encode(Sha256::digest(text))))
                .collect(),
            unsupported: Vec::new(),
            disclosures: disclosures(self.path)
                .iter()
                .map(|text| (*text).to_owned())
                .collect(),
        })
    }

    /// Every caller's key, which must never reach the provider.
    pub fn caller_keys(&self) -> Vec<String> {
        let mut keys = self.secrets.callers();
        keys.push(self.secrets.get("OUTSIDER").to_owned());
        keys
    }

    /// Every call the gateway has persisted so far, read the way its
    /// operator would read it, never from its process.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read or a record does not
    /// have the product's shape.
    pub async fn logs(&self) -> Result<Vec<Log>> {
        let table = match self.path {
            Path::Control => return Ok(Vec::new()),
            Path::Wyrd => return self.wyrd_logs().await,
            Path::LiteLlm => "\"LiteLLM_SpendLogs\"",
            Path::MaximBifrost => "logs",
            Path::Kong => "",
        };
        let select = format!("SELECT to_jsonb(stored) FROM {table} stored");
        let text = if self.path == Path::Kong {
            self.compose(&[
                "exec",
                "-T",
                "collector",
                "sh",
                "-c",
                "cat /var/lib/vector/calls.ndjson 2>/dev/null || true",
            ])
            .await?
        } else {
            let psql = "psql -h 127.0.0.1 -p 15432 -U gateway -At -c".split(' ');
            let mut arguments = vec!["exec", "-T", "postgres"];
            arguments.extend(psql);
            arguments.push(&select);
            self.compose(&arguments).await?
        };
        text.lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let stored = serde_json::from_str(line)?;
                Ok(self.judge(line, normalize(self.path, &stored)?))
            })
            .collect()
    }

    /// Whether the gateway holds no call or record it has yet to write. Wyrd
    /// says so itself: no gateway call is active and the outboxes that feed
    /// Scribe are empty. The others expose no such reading, so only their
    /// persisted records can show they are complete.
    ///
    /// # Errors
    ///
    /// Returns an error when Wyrd's metrics cannot be read or lack either
    /// reading.
    pub async fn drained(&self) -> Result<bool> {
        if self.path != Path::Wyrd {
            return Ok(true);
        }
        let url = format!("http://127.0.0.1:{}/metrics", metrics_port());
        let exposed = reqwest::get(url).await?.error_for_status()?.text().await?;
        let held = |family: &str| {
            total(&exposed, family).ok_or_else(|| format!("wyrd-server reports no {family}"))
        };
        Ok(held("wyrd_gateway_active_calls")? + held("outbox_pending")? <= 0.0)
    }

    /// Wyrd's persisted calls, through the authorized query client.
    ///
    /// # Errors
    ///
    /// Returns a refused or broken query, or a row of another shape.
    async fn wyrd_logs(&self) -> Result<Vec<Log>> {
        let wyrd = self.wyrd.as_ref().ok_or("wyrd-server is not running")?;
        let mut stream = Bifrost::query_only(&wyrd.admin)
            .stream(
                "SELECT request_id, sub_principal_id, requested_model, outcome, error_code, \
                 usage, CAST(date_part('epoch', terminal_at) * 1000 AS DOUBLE) \
                 - CAST(date_part('epoch', started_at) * 1000 AS DOUBLE) AS duration_ms, \
                 timing, attempts, payload_object_refs, \
                 to_json(request_payload) AS request_payload, \
                 to_json(response_payload) AS response_payload \
                 FROM bifrost.gateway.calls",
                &[],
                None,
            )
            .await?;
        let mut writer = LineDelimitedWriter::new(Vec::new());
        while let Some(batch) = stream.next_batch().await? {
            writer.write(&batch)?;
        }
        writer.finish()?;
        String::from_utf8(writer.into_inner())?
            .lines()
            .map(|line| {
                let stored = serde_json::from_str(line)?;
                Ok(self.judge(line, wyrd_log(&stored, &wyrd.principals)))
            })
            .collect()
    }

    /// `log`, marked with whether its `stored` text quotes a body or key.
    fn judge(&self, stored: &str, log: Log) -> Log {
        let keys = self.caller_keys();
        Log {
            body: log.body || self.corpus.quoted(stored),
            secret: keys
                .iter()
                .map(String::as_str)
                .chain([self.secrets.get("PROVIDER_KEY")])
                .any(|key| stored.contains(key)),
            ..log
        }
    }

    /// The cumulative CPU microseconds of every service, each read in its
    /// own container, and of the native server.
    ///
    /// # Errors
    ///
    /// Returns an error when any service's usage cannot be read.
    pub async fn cpu_usec(&self) -> Result<u64> {
        let mut total = match &self.wyrd {
            Some(wyrd) => {
                let workers = wyrd.server.worker_cpu_usec();
                wyrd.server.cpu_usec().ok_or("wyrd-server is gone")? + workers.unwrap_or_default()
            }
            None => 0,
        };
        for container in self.containers().await? {
            let stat = docker(&["exec", &container, "cat", "/sys/fs/cgroup/cpu.stat"]).await?;
            total += stat
                .lines()
                .find_map(|line| line.strip_prefix("usage_usec "))
                .and_then(|usage| usage.trim().parse::<u64>().ok())
                .ok_or("a container reports no CPU usage")?;
        }
        Ok(total)
    }

    /// The process ids on this host every member of the stack descends
    /// from.
    ///
    /// # Errors
    ///
    /// Returns an error when Docker does not name a container's process.
    pub async fn processes(&self) -> Result<Vec<u32>> {
        let mut roots = Vec::new();
        if let Some(wyrd) = &self.wyrd {
            roots.push(wyrd.server.pid().ok_or("wyrd-server is gone")?);
        }
        for container in self.containers().await? {
            let pid = docker(&["inspect", "--format", "{{.State.Pid}}", &container]).await?;
            roots.push(pid.trim().parse()?);
        }
        Ok(roots)
    }

    /// The ids of the stack's running containers.
    ///
    /// # Errors
    ///
    /// Returns an error when Docker cannot list them or one has stopped.
    async fn containers(&self) -> Result<Vec<String>> {
        let running = self.compose(&["ps", "--quiet"]).await?;
        let running: Vec<String> = running.lines().map(str::to_owned).collect();
        let declared = self.compose(&["config", "--services"]).await?;
        if running.len() != declared.lines().count() {
            return Err("a service stopped".into());
        }
        Ok(running)
    }

    /// Stops and removes the whole stack and returns what is still there:
    /// nothing, unless teardown failed.
    ///
    /// It removes whatever part of the stack exists, so it also cleans up
    /// after a start that failed or was cancelled. Dropping this future
    /// leaves the rest deployed: the caller keeps the stack until it has
    /// returned, and calls it again after an interruption.
    pub async fn down(&mut self) -> Vec<String> {
        let mut left = Vec::new();
        if let Some(wyrd) = self.wyrd.take() {
            let log = self.scratch.path().join("wyrd-server.log");
            if let Err(error) = wyrd.server.stop(&log).await {
                left.push(format!("wyrd-server: {error}"));
            }
        }
        if let Err(error) = self
            .compose(&["down", "--volumes", "--remove-orphans", "--timeout", "20"])
            .await
        {
            left.push(self.secrets.redact(&error.to_string()));
        }
        let project = format!("label=com.docker.compose.project={}", self.project());
        for (kind, list) in [
            ("container", &["ps", "--all"][..]),
            ("volume", &["volume", "ls"]),
            ("network", &["network", "ls"]),
        ] {
            let mut arguments = list.to_vec();
            arguments.extend(["--quiet", "--filter", &project]);
            match docker(&arguments).await {
                Ok(listed) => left.extend(listed.lines().map(|id| format!("{kind} {id}"))),
                Err(error) => left.push(format!("unlisted {kind}s: {error}")),
            }
        }
        left
    }

    /// The Compose project every object of the stack is labelled with.
    fn project(&self) -> String {
        format!("wyrd-leaderboard-{}", self.path.id())
    }

    /// Runs `docker compose` on the stack's project and returns its output.
    ///
    /// # Errors
    ///
    /// Returns the command's own error output when it fails.
    async fn compose(&self, arguments: &[&str]) -> Result<String> {
        let file = self
            .root
            .join(CONFIGURATION)
            .join(self.path.id())
            .join("compose.yaml");
        let mut command = Command::new("docker");
        command
            .args(["compose", "--project-name", &self.project(), "--file"])
            .arg(file)
            .args(arguments)
            .envs(&self.environment);
        output(command).await
    }
}

/// This machine's loopback as a container on Docker's host network names it.
/// Docker runs containers in a virtual machine everywhere but Linux, and
/// names the machine outside it `host.docker.internal`.
#[must_use]
pub fn contained_loopback() -> &'static str {
    if std::env::consts::OS == "linux" {
        "127.0.0.1"
    } else {
        "host.docker.internal"
    }
}

/// How a product writes its records, what a crash loses, and what else it
/// must run.
const fn disclosures(path: Path) -> &'static [&'static str] {
    match path {
        Path::Control => &["The driver calls the provider directly."],
        Path::Wyrd => &[
            "Calls and authorization decisions are staged in process memory and appended to \
             Bifrost in the background; a crash loses what was not yet appended.",
            "Every call also writes an audit record.",
            "Requires PostgreSQL. Serves plaintext on loopback only, so every call also crosses \
             a same-host nginx TCP proxy, counted in the stack.",
            "Runs as a native process; the other gateways run in containers on the host's network.",
        ],
        Path::LiteLlm => &[
            "Spend logs are queued in process memory and written to PostgreSQL in batches; a \
             crash loses the queue.",
            "Runs one worker per CPU. Requires PostgreSQL.",
        ],
        Path::MaximBifrost => &[
            "Logs are queued in process memory and written to PostgreSQL in batches every few \
             seconds; a crash loses the queue.",
            "Requires PostgreSQL for its configuration and logs.",
        ],
        Path::Kong => &[
            "HTTP Log queues entries in process memory and posts them after the response; a \
             crash loses the queue.",
            "Raises nginx's 8 KiB request buffer, which would spill a question to a file, and \
             turns its response buffering off.",
            "Ends a stream with `[DONE]` but not the newline after it.",
            "Requires a collector: Vector appends each record to a file through a disk buffer.",
            "Runs the Kong Gateway Enterprise image without a license, which serves a \
             declarative configuration read-only. The open-source 3.9 image only estimates a \
             stream's tokens, so its records cannot be reconciled.",
        ],
    }
}

/// The sum of every series of `family` in the Prometheus text `exposed`, or
/// `None` when it has none.
fn total(exposed: &str, family: &str) -> Option<f64> {
    let values: Vec<f64> = exposed
        .lines()
        .filter_map(|line| line.strip_prefix(family))
        .filter(|rest| rest.starts_with(['{', ' ']))
        .filter_map(|rest| rest.rsplit(' ').next()?.parse().ok())
        .collect();
    (!values.is_empty()).then(|| values.iter().sum())
}

/// The normalized form of one `stored` record of `path`.
///
/// # Errors
///
/// Returns an error when the record lacks a field the product always
/// writes.
fn normalize(path: Path, stored: &Value) -> Result<Log> {
    let text = |pointer: &str| stored.pointer(pointer).and_then(Value::as_str);
    let count = |pointer: &str| {
        stored
            .pointer(pointer)
            .and_then(Value::as_u64)
            .unwrap_or_default()
    };
    let empty = |pointer: &str| match stored.pointer(pointer) {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => matches!(text.as_str(), "" | "{}" | "[]" | "null"),
        Some(Value::Object(fields)) => fields.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    };
    let duration = |pointer: &str| stored.pointer(pointer).and_then(Value::as_f64);
    let (id, caller, model, succeeded, tokens, duration_ms, bodies) = match path {
        Path::LiteLlm => (
            text("/litellm_call_id"),
            text("/metadata/user_api_key_alias"),
            text("/model_group"),
            text("/status") == Some("success"),
            [count("/prompt_tokens"), count("/completion_tokens")],
            duration("/request_duration_ms"),
            ["/messages", "/response", "/proxy_server_request"],
        ),
        Path::MaximBifrost => (
            text("/id"),
            text("/virtual_key_name"),
            text("/model"),
            text("/status") == Some("success"),
            [count("/prompt_tokens"), count("/completion_tokens")],
            duration("/latency"),
            ["/input_history", "/output_message", "/raw_request"],
        ),
        Path::Kong => (
            text("/request/headers/x-request-id"),
            text("/consumer/username"),
            text("/ai/proxy/meta/request_model"),
            stored.pointer("/response/status") == Some(&json!(200)),
            [
                count("/ai/proxy/usage/prompt_tokens"),
                count("/ai/proxy/usage/completion_tokens"),
            ],
            duration("/latencies/request"),
            ["/ai/proxy/payload", "/request/body", "/response/body"],
        ),
        Path::Control | Path::Wyrd => return Err("this path keeps no such records".into()),
    };
    if succeeded && (id.is_none() || caller.is_none() || model.is_none() || duration_ms.is_none()) {
        return Err(format!("a {path} record lacks its id, caller, model or duration").into());
    }
    Ok(Log {
        id: id.and_then(|id| Uuid::parse_str(id).ok()),
        caller: caller.unwrap_or_default().to_owned(),
        model: model.unwrap_or_default().to_owned(),
        succeeded,
        input_tokens: tokens[0],
        output_tokens: tokens[1],
        duration_ms: duration_ms.unwrap_or_default(),
        body: !bodies.iter().all(|pointer| empty(pointer)),
        secret: false,
    })
}

/// The normalized form of one `stored` row of `bifrost.gateway.calls`, whose
/// principal `principals` names. A field it lacks is left empty, which no
/// expected call matches.
fn wyrd_log(stored: &Value, principals: &BTreeMap<String, String>) -> Log {
    let text = |pointer: &str| stored.pointer(pointer).and_then(Value::as_str);
    let tokens = |dimension: &str| {
        stored["usage"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|used| used["dimension"] == dimension)
            .filter_map(|used| used["quantity"].as_str()?.parse::<f64>().ok())
            .sum::<f64>()
            .to_u64()
            .unwrap_or_default()
    };
    Log {
        id: text("/request_id").and_then(|id| Uuid::parse_str(id).ok()),
        caller: text("/sub_principal_id")
            .and_then(|principal| principals.get(principal).cloned())
            .unwrap_or_default(),
        model: text("/requested_model/model")
            .unwrap_or_default()
            .to_owned(),
        succeeded: text("/outcome") == Some("succeeded"),
        input_tokens: tokens("input_tokens"),
        output_tokens: tokens("output_tokens"),
        duration_ms: stored["duration_ms"].as_f64().unwrap_or_default(),
        body: !stored["request_payload"].is_null()
            || !stored["response_payload"].is_null()
            || stored["payload_object_refs"]
                .as_array()
                .is_some_and(|objects| !objects.is_empty()),
        secret: false,
    }
}

/// SHA-256 of the file at `path`.
///
/// # Errors
///
/// Returns an error when it cannot be read.
pub fn sha256_file(path: &FilePath) -> Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// Writes a fresh [`WRAPPING_KEY`] to `directory` as the server's `file`
/// backend requires it: 32 bytes in base64 that only their owner can read.
///
/// # Errors
///
/// Returns an error when the directory or file cannot be written.
fn write_wrapping_key(directory: &FilePath) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    // Hexadecimal digits are base64 digits too, so 42 random ones and a zero
    // are the base64 of 32 bytes.
    let digits = [Uuid::new_v4(), Uuid::new_v4()].map(|half| half.simple().to_string());
    let key = format!("{:.42}A=", digits.concat());
    std::fs::create_dir(directory)?;
    std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join(WRAPPING_KEY))?
        .write_all(key.as_bytes())?;
    Ok(())
}

/// Lets a container's own user read the filled-in files, which hold only
/// this run's synthetic keys.
///
/// # Errors
///
/// Returns an error when a permission cannot be set.
fn open_to_containers(directory: &FilePath) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755))?;
    for entry in std::fs::read_dir(directory)? {
        std::fs::set_permissions(entry?.path(), std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

/// Runs `docker` with `arguments` and returns its output.
///
/// # Errors
///
/// Returns the command's own error output when it fails.
async fn docker(arguments: &[&str]) -> Result<String> {
    let mut command = Command::new("docker");
    command.args(arguments);
    output(command).await
}

/// Runs `command` and returns what it printed.
///
/// # Errors
///
/// Returns its error output when it fails.
async fn output(mut command: Command) -> Result<String> {
    let finished = command
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    if !finished.status.success() {
        return Err(format!(
            "docker failed: {}",
            String::from_utf8_lossy(&finished.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8(finished.stdout)?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{normalize, wyrd_log};
    use crate::Path;

    /// Each product's stored record yields the same account of a call, and
    /// a stored body is seen in the column that would hold it.
    ///
    /// # Panics
    ///
    /// Panics when a product's record is misread.
    #[test]
    fn every_products_record_reads_as_one_account() {
        let id = "01234567-89ab-4def-8123-000000000001";
        let stored = [
            (
                Path::LiteLlm,
                json!({
                    "litellm_call_id": id, "model_group": "doc-model", "status": "success",
                    "metadata": {"user_api_key_alias": "caller-1"}, "prompt_tokens": 8_000,
                    "completion_tokens": 300, "request_duration_ms": 1_181, "messages": {},
                    "response": {}, "proxy_server_request": "{}",
                }),
                "messages",
            ),
            (
                Path::MaximBifrost,
                json!({
                    "id": id, "model": "doc-model", "status": "success", "prompt_tokens": 8_000,
                    "virtual_key_name": "caller-1", "completion_tokens": 300, "latency": 1_181.0,
                    "input_history": "",
                }),
                "input_history",
            ),
        ];
        for (path, mut record, body) in stored {
            let log = normalize(path, &record).unwrap();
            assert_eq!(log.id.unwrap().to_string(), id);
            assert_eq!(
                (log.caller.as_str(), log.model.as_str()),
                ("caller-1", "doc-model")
            );
            assert_eq!((log.input_tokens, log.output_tokens), (8_000, 300));
            assert!(log.succeeded && !log.body && (log.duration_ms - 1_181.0).abs() < 1.0);
            record[body] = json!("[{\"role\":\"user\"}]");
            assert!(normalize(path, &record).unwrap().body);
            record.as_object_mut().unwrap().remove("model");
            record.as_object_mut().unwrap().remove("model_group");
            assert!(normalize(path, &record).is_err());
        }
        let principals = BTreeMap::from([("p-1".to_owned(), "caller-1".to_owned())]);
        let mut row = json!({
            "request_id": id, "sub_principal_id": "p-1", "outcome": "succeeded",
            "requested_model": {"deployment": "provider", "model": "doc-model"},
            "usage": [
                {"dimension": "input_tokens", "unit": "tokens", "quantity": "8000"},
                {"dimension": "output_tokens", "unit": "tokens", "quantity": "300"},
            ],
            "duration_ms": 1_181.5, "payload_object_refs": [],
        });
        let log = wyrd_log(&row, &principals);
        assert_eq!(log.id.unwrap().to_string(), id);
        assert_eq!((log.input_tokens, log.output_tokens), (8_000, 300));
        assert!(log.caller == "caller-1" && log.succeeded && !log.body);
        row["request_payload"] = json!(r#"{"messages":[]}"#);
        assert!(wyrd_log(&row, &principals).body);
    }
}
