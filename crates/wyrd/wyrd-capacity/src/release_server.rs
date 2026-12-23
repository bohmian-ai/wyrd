//! One release `wyrd-server`, started the way the local-development guide
//! (`docs/src/content/docs/self-hosting/local-development.svx`) tells an
//! operator to, for the opt-in benchmark binaries.
//!
//! The operator steps are: `wyrd-server migrate` runs as the platform login;
//! `wyrd-server` serves with the environment the Postgres wrapper exported;
//! `wyrd-server setup --tenant` prints each tenant's admin credential, the
//! first run also disclosing the platform credential the later runs present.
//! The benchmarks add only what the guide leaves to the operator:
//! `WYRD_STORAGE_URL`, which has no default, pointing at a `file://`
//! directory; a working directory so the server's `.wyrd/` state lands in a
//! temporary root; and any extra environment a benchmark names. The server
//! is a plain child process with the whole [`Host`]'s CPU and memory on every
//! supported OS: no OS scope, quota, or limit bounds it, and its CPU and
//! memory are read through `sysinfo` by PID.
//! The wrapper's test-fixture `WYRD_DB_MAX_CONNECTIONS` and
//! `WYRD_DB_MAX_CONNECTIONS_VALA` caps are removed, so
//! the pools run at the server's defaults. Every other setting is the server's
//! default.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) mod os;

pub use os::{HostLoad, MemoryReadings, PEAK_SAMPLE_INTERVAL_MS, PeakSampler};

use futures_util::{StreamExt as _, TryStreamExt as _};
use secrecy::{ExposeSecret, SecretString};
use tempfile::TempDir;

/// The server's default public HTTP address, as the guide exports it in
/// `WYRD_SERVER_URL`.
pub const SERVER_URL: &str = "http://127.0.0.1:8080";

/// The server's default metrics listener address, one port above HTTP.
pub const METRICS_PORT: u16 = 8081;

/// Resolves the benchmark server HTTP port, honoring an optional
/// `WYRD_BENCH_PORT` override (default `8080`) so local benchmarks can run
/// alongside another dev `wyrd-server` without port conflicts.
#[must_use]
pub fn bench_http_port() -> u16 {
    std::env::var("WYRD_BENCH_PORT")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(8080)
}

/// Returns the active benchmark server HTTP base URL (`http://127.0.0.1:<port>`).
#[must_use]
pub fn server_url() -> String {
    format!("http://127.0.0.1:{}", bench_http_port())
}

/// Returns the active benchmark server metrics port (`http_port + 1`).
#[must_use]
pub fn metrics_port() -> u16 {
    bench_http_port().saturating_add(1)
}

/// The machine a benchmark ran on, which labels its report: results are
/// comparable only between reports whose hosts match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    /// CPU model name, or `unknown` when the OS reports none.
    pub cpu_model: String,
    /// CPUs this process may run on.
    pub cpus: usize,
    /// Physical memory in bytes.
    pub memory_bytes: u64,
    /// Operating system, as [`std::env::consts::OS`] names it.
    pub os: &'static str,
    /// Operating system version, or `unknown` when the OS reports none.
    pub os_version: String,
    /// CPU architecture, as [`std::env::consts::ARCH`] names it.
    pub arch: &'static str,
}

/// vCPUs of the standard benchmark pod: the server sizes every runtime and
/// worker pool from this many CPUs (`WYRD_BIFROST_EFFECTIVE_CPU`), and
/// per-vCPU readings divide by it. It is the server's own configured shape,
/// not OS isolation, so measured cores used can still exceed it briefly.
pub const SERVER_VCPUS: usize = 16;

/// Process memory of the standard benchmark pod, 32 GiB
/// (`WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES`); every Bifrost budget,
/// including the Scribe memtable default, derives from it.
pub const SERVER_MEMORY_BYTES: u64 = 32 * 1024 * 1024 * 1024;

impl Host {
    /// Reads the running machine's CPU model, CPU count, memory, OS, and
    /// architecture.
    ///
    /// # Errors
    ///
    /// Returns an error when the CPU count or physical memory cannot be read.
    pub fn detect() -> Result<Self> {
        Ok(Self {
            cpu_model: os::cpu_model(),
            cpus: std::thread::available_parallelism()?.get(),
            memory_bytes: os::memory_bytes()?,
            os: std::env::consts::OS,
            os_version: os::os_version(),
            arch: std::env::consts::ARCH,
        })
    }

    /// One-line fingerprint such as `AMD Ryzen 9 9950X, 32 CPU / 61 GiB, linux`.
    pub fn describe(&self) -> String {
        format!(
            "{}, {} CPU / {} GiB, {}",
            self.cpu_model,
            self.cpus,
            self.memory_bytes >> 30,
            self.os
        )
    }
}

/// How long the server may take to report ready on `/readyz`.
const READY_TIMEOUT: Duration = Duration::from_mins(2);

/// How long the server may take to exit after `SIGTERM`: the kind pods'
/// `terminationGracePeriodSeconds`, 10 s beyond the server's default 35 s
/// shutdown drain budget. A benchmark that bounds its own lifetime reserves
/// this much per replica for [`LocalServer::stop`].
pub const STOP_GRACE: Duration = Duration::from_secs(45);

/// Username of the human administrator `setup` creates for each bench tenant.
const BENCH_ADMIN_USERNAME: &str = "bench-admin";

/// Password of each bench tenant's human administrator. The benchmark never
/// signs in with it; `setup` requires one.
const BENCH_ADMIN_PASSWORD: &str = "wyrd bench administrator";

/// Why starting, observing, or stopping the release server failed.
#[derive(Debug, thiserror::Error)]
pub enum ReleaseServerError {
    /// A process, file, or OS probe operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A `/readyz` or `/metrics` request failed.
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    /// The server or an operator subcommand misbehaved.
    #[error("{0}")]
    Server(String),
}

impl From<&str> for ReleaseServerError {
    /// Wraps a static failure description.
    fn from(message: &str) -> Self {
        Self::Server(message.to_owned())
    }
}

impl From<String> for ReleaseServerError {
    /// Wraps a formatted failure description.
    fn from(message: String) -> Self {
        Self::Server(message)
    }
}

/// Result of every release-server operation.
pub type Result<T> = std::result::Result<T, ReleaseServerError>;

/// One tenant `wyrd-server setup` provisioned.
pub struct SetupTenant {
    /// The tenant slug passed to `setup --tenant`.
    pub slug: String,
    /// The data tenant id `setup` printed.
    pub tenant_id: String,
    /// The tenant's admin credential, as the guide exports it in `WYRD_API_KEY`.
    pub api_key: SecretString,
}

/// Reply returned by [`LocalServer::enable_compaction`].
#[derive(Debug, Clone, serde::Deserialize)]
pub struct EnableCompactionReply {
    /// True when `skip_if_single_file` was set and the table already had 1 data file.
    pub skipped: bool,
    /// Current Iceberg snapshot id before compaction.
    pub before_snapshot_id: Option<i64>,
    /// Value of `total-data-files` in the current snapshot summary, if present.
    pub before_data_files: Option<String>,
}

/// Reply returned by [`LocalServer::compaction_status`].
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CompactionStatusReply {
    /// Current Iceberg snapshot id, if any snapshot exists.
    pub current_snapshot_id: Option<i64>,
    /// Value of `total-data-files` in the current snapshot summary, if present.
    pub data_files: Option<String>,
}

/// Footer and shredded-key summary of one sealed Vortex file returned by
/// [`LocalServer::inspect_vortex`].
#[derive(Debug, Clone, serde::Deserialize)]
pub struct VortexFileSummary {
    /// Row count recorded in the sealed Vortex footer.
    pub row_count: u64,
    /// Keys shredded under `attributes.typed_value` when the file is a span
    /// file (`span_id` and `attributes` present), or `None` otherwise.
    pub shredded_span_keys: Option<Vec<String>>,
}

/// `setup` processes [`LocalServer::start`] runs at once after the first,
/// so a thousand-tenant fixture provisions without a thousand concurrent
/// operator processes.
const SETUP_CONCURRENCY: usize = 16;

/// A running `wyrd-server` and the tenants its `setup` runs provisioned.
///
/// Dropping it kills the process; [`LocalServer::stop`] is the clean exit.
pub struct LocalServer {
    /// Working directory holding `.wyrd/` state, the log, and the default store.
    root: TempDir,
    /// Optional caller-owned persistent store directory that survives server drop.
    storage_override: Option<PathBuf>,
    /// The serving process until it is reaped.
    child: Option<Child>,
    /// The machine the process runs on.
    host: Host,
    /// Tenants in the order `setup` provisioned them.
    tenants: Vec<SetupTenant>,
    /// The platform root credential the first `setup` disclosed, kept only
    /// in this process's memory for the server's lifetime.
    platform: Option<SecretString>,
}

impl LocalServer {
    /// Migrates `binary` with the database URLs the Postgres wrapper exported
    /// and serves it as a plain child with `env` added, then runs `setup` once
    /// per slug in `tenants`, returning once `/readyz` answers 200 and every
    /// tenant's credential was printed.
    ///
    /// The first `setup` initializes the platform root and discloses its
    /// credential; later runs present it as `WYRD_PLATFORM_CREDENTIAL`, as
    /// the guide tells an operator adding a tenant to do, and run
    /// [`SETUP_CONCURRENCY`] at a time, since each provisions its own tenant
    /// through the server. Tenants keep the order of `tenants`.
    ///
    /// # Errors
    ///
    /// Returns an error when `migrate` or a
    /// `setup` fails or prints no credential, the server exits or never
    /// becomes ready, or the host cannot be read.
    ///
    /// # Cancellation
    ///
    /// Every child is owned while this future is pending, so a caller's
    /// deadline drops it at its next yield without waiting for a child: a
    /// `migrate` or `setup` still running is killed and reaped with its
    /// stderr printed, and the serving replica is killed
    /// and reaped with its working directory, `server.log`, and each
    /// `setup`'s stderr file kept. Rows `migrate` and the finished `setup`s
    /// wrote stay in the database; a retry starts from a fresh database.
    pub async fn start(binary: &Path, tenants: &[&str], env: &[(&str, &str)]) -> Result<Self> {
        Self::start_inner(binary, None, tenants, env).await
    }

    /// Like [`Self::start`], but publishes into caller-owned `storage_dir`
    /// instead of a temporary directory so the published object store survives
    /// after the server stops.
    ///
    /// # Errors
    ///
    /// As [`Self::start`].
    pub async fn start_with_storage(
        binary: &Path,
        storage_dir: PathBuf,
        tenants: &[&str],
        env: &[(&str, &str)],
    ) -> Result<Self> {
        Self::start_inner(binary, Some(storage_dir), tenants, env).await
    }

    /// Serves `binary` against a pre-populated `storage_dir` and already-migrated
    /// database using a previously provisioned `api_key`, keeping a fresh
    /// temporary working directory for logs and WAL.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot spawn, exits, or never becomes
    /// ready.
    pub async fn start_reusing_storage(
        binary: &Path,
        storage_dir: PathBuf,
        api_key: SecretString,
        env: &[(&str, &str)],
    ) -> Result<Self> {
        let root = tempfile::Builder::new().prefix("wyrd-bench-").tempdir()?;
        let storage_url = format!("file://{}", storage_dir.display());
        let mut server = Self::serve(binary, root, Some(storage_dir), &storage_url, env).await?;
        server.tenants.push(SetupTenant {
            slug: "bench".to_owned(),
            tenant_id: String::new(),
            api_key,
        });
        Ok(server)
    }

    async fn start_inner(
        binary: &Path,
        storage_override: Option<PathBuf>,
        tenants: &[&str],
        env: &[(&str, &str)],
    ) -> Result<Self> {
        let root = tempfile::Builder::new().prefix("wyrd-bench-").tempdir()?;
        let storage = storage_override
            .clone()
            .unwrap_or_else(|| root.path().join("storage"));
        std::fs::create_dir_all(&storage)?;
        let storage_url = format!("file://{}", storage.display());
        let workdir = root.path().to_path_buf();
        OperatorRun::spawn(
            operator(binary, &workdir, &storage_url, env).arg("migrate"),
            &workdir.join("migrate.stderr"),
            None,
        )?
        .finish()
        .await?;
        let mut server = Self::serve(binary, root, storage_override, &storage_url, env).await?;

        let Some((first, rest)) = tenants.split_first() else {
            return Ok(server);
        };
        let (tenant, disclosed) = setup_tenant(
            binary,
            &workdir,
            &storage_url,
            env,
            first,
            server.platform.clone(),
        )
        .await?;
        server.tenants.push(tenant);
        if server.platform.is_none() {
            server.platform = disclosed;
        }
        // Collected first: a lazy `map` here makes the caller's future
        // generic over the slice lifetime, which `Send` bounds reject.
        let setups: Vec<_> = rest
            .iter()
            .map(|slug| {
                setup_tenant(
                    binary,
                    &workdir,
                    &storage_url,
                    env,
                    slug,
                    server.platform.clone(),
                )
            })
            .collect();
        let later: Vec<_> = futures_util::stream::iter(setups)
            .buffered(SETUP_CONCURRENCY)
            .try_collect()
            .await?;
        server
            .tenants
            .extend(later.into_iter().map(|(tenant, _)| tenant));
        Ok(server)
    }

    /// Serves `binary` from `root` as a plain child and waits until it is
    /// ready.
    ///
    /// The process-wide rustls provider is installed first, because the
    /// readiness and metrics probes build reqwest clients, which carry no
    /// provider of their own.
    ///
    /// # Errors
    ///
    /// Returns an error when the rustls provider cannot be installed, the
    /// host cannot be read, or the process cannot spawn, exits, or never
    /// becomes ready.
    async fn serve(
        binary: &Path,
        root: TempDir,
        storage_override: Option<PathBuf>,
        storage_url: &str,
        env: &[(&str, &str)],
    ) -> Result<Self> {
        wyrd_tls::install_crypto_provider().map_err(|error| error.to_string())?;
        let mut server = Self {
            host: Host::detect()?,
            child: None,
            root,
            storage_override,
            tenants: Vec::new(),
            platform: None,
        };
        server.launch(binary, storage_url, env).await?;
        Ok(server)
    }

    /// Stops the serving process and serves `binary` again from the same
    /// working directory, store, database and tenants with `env` added, so
    /// one provisioned fixture can be measured under two server
    /// configurations.
    ///
    /// # Errors
    ///
    /// Returns an error when the old process exits unsuccessfully or
    /// outlives its grace, or the new one cannot spawn, exits, or never
    /// becomes ready.
    pub async fn restart(&mut self, binary: &Path, env: &[(&str, &str)]) -> Result<()> {
        self.restart_after(binary, env, |_, _| Ok(())).await
    }

    /// Terminates the running server process, invokes `between` with the
    /// durable storage directory and server working directory (where
    /// `.wyrd/bifrost` WAL/local state lives) while zero server processes hold
    /// file descriptors or memory mappings, and launches `binary` again.
    ///
    /// Used by ClickBench's official true-cold query cycle (`stop -> flush OS
    /// page cache -> start`) so kernel page eviction runs after the server
    /// process has exited.
    ///
    /// # Errors
    ///
    /// Returns an error when the old process fails to stop, `between` fails,
    /// or the new process cannot spawn or become ready.
    pub async fn restart_after<F>(
        &mut self,
        binary: &Path,
        env: &[(&str, &str)],
        between: F,
    ) -> Result<()>
    where
        F: FnOnce(&Path, &Path) -> std::result::Result<(), String>,
    {
        self.terminate().await?;
        let storage_dir = self.storage_dir();
        let workdir = self.root.path().to_path_buf();
        between(&storage_dir, &workdir)?;
        let storage_url = format!("file://{}", storage_dir.display());
        self.launch(binary, &storage_url, env).await
    }

    /// Stops the server, invokes `between(&storage_dir, &workdir)` while zero
    /// server processes exist, spawns `binary` WITHOUT waiting for `/readyz`,
    /// and returns the [`Instant`] recorded immediately before `spawn` (strictly
    /// after shutdown and cache eviction) so callers can mirror upstream
    /// ClickBench's `startup_time` formula.
    ///
    /// # Errors
    ///
    /// Returns an error when the old process fails to stop, `between` fails,
    /// or the new process cannot be spawned.
    pub async fn respawn_unready_after<F>(
        &mut self,
        binary: &Path,
        env: &[(&str, &str)],
        between: F,
    ) -> Result<Instant>
    where
        F: FnOnce(&Path, &Path) -> std::result::Result<(), String>,
    {
        self.terminate().await?;
        let storage_dir = self.storage_dir();
        let workdir = self.root.path().to_path_buf();
        between(&storage_dir, &workdir)?;
        let storage_url = format!("file://{}", storage_dir.display());
        let spawned_at = Instant::now();
        self.spawn_process(binary, &storage_url, env)?;
        Ok(spawned_at)
    }

    /// Returns `Ok(Some(status))` if the child exited early, `Ok(None)` if it
    /// is still running.
    ///
    /// # Errors
    ///
    /// Returns an error if querying process exit status fails.
    pub fn try_wait_exit(&mut self) -> Result<Option<std::process::ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        Ok(child.try_wait()?)
    }

    /// The server working directory (containing `server.log` and `.wyrd/`).
    pub fn workdir(&self) -> &Path {
        self.root.path()
    }

    /// Spawns the serving process with resource limits resolved via
    /// [`resolve_resource_limits`]: when `WYRD_USE_NATIVE_RESOURCES` is `"1"`
    /// or `"true"`, CPU and memory caps are omitted so `wyrd-server`
    /// auto-detects native host resources; otherwise
    /// `WYRD_BIFROST_EFFECTIVE_CPU`/`WYRD_CPU_LIMIT` and
    /// `WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES`/`WYRD_MEMORY_LIMIT_BYTES`
    /// override the default pod shape ([`SERVER_VCPUS`], [`SERVER_MEMORY_BYTES`],
    /// or host memory when smaller), unless `env` overrides them. Clears any
    /// inherited `WYRD_METRICS_BENCHMARK_SNAPSHOT` and
    /// `WYRD_BENCH_ALLOCATION_TRACKING` unless `env` sets them, keeping
    /// non-allocation runs clean and vanilla binaries launchable.
    /// Appends to `server.log` and waits until the server is ready.
    ///
    /// # Errors
    ///
    /// Returns an error when the log cannot open or the process cannot
    /// spawn, exits, or never becomes ready.
    fn spawn_process(
        &mut self,
        binary: &Path,
        storage_url: &str,
        env: &[(&str, &str)],
    ) -> Result<()> {
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.log_path())?;
        let use_native = std::env::var("WYRD_USE_NATIVE_RESOURCES").ok();
        let cpu_limit = std::env::var("WYRD_CPU_LIMIT").ok();
        let effective_cpu = std::env::var("WYRD_BIFROST_EFFECTIVE_CPU").ok();
        let mem_limit = std::env::var("WYRD_MEMORY_LIMIT_BYTES").ok();
        let process_mem_limit = std::env::var("WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES").ok();
        let (resolved_cpu, resolved_mem) = resolve_resource_limits(
            use_native.as_deref(),
            cpu_limit.as_deref(),
            effective_cpu.as_deref(),
            mem_limit.as_deref(),
            process_mem_limit.as_deref(),
            self.host.memory_bytes,
        );
        let limits = (resolved_cpu.as_deref(), resolved_mem.as_deref());
        let child = build_launch_command(binary, self.root.path(), storage_url, limits, env)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        self.child = Some(child);
        Ok(())
    }

    async fn launch(
        &mut self,
        binary: &Path,
        storage_url: &str,
        env: &[(&str, &str)],
    ) -> Result<()> {
        self.spawn_process(binary, storage_url, env)?;
        self.await_ready().await
    }

    /// The machine the server runs on.
    pub fn host(&self) -> &Host {
        &self.host
    }

    /// The process's log, which [`LocalServer::stop`] later copies out; it
    /// grows while the process runs.
    pub fn log_path(&self) -> PathBuf {
        self.root.path().join("server.log")
    }

    /// PID of the serving `wyrd-server`; `None` once it was stopped.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// The first tenant's admin credential, as the guide exports it in
    /// `WYRD_API_KEY`.
    ///
    /// # Panics
    ///
    /// Panics when the server was started with no tenant.
    pub fn api_key(&self) -> &SecretString {
        &self
            .tenants
            .first()
            .expect("the server was started with at least one tenant")
            .api_key
    }

    /// The platform root credential the first `setup` disclosed, or `None`
    /// when the server was started with no tenant.
    pub const fn platform_credential(&self) -> Option<&SecretString> {
        self.platform.as_ref()
    }

    /// Exchanges the server's platform root credential for a platform session
    /// access token via `POST /auth/platform/token`.
    ///
    /// # Errors
    /// Returns an error when no platform credential was disclosed or the token
    /// exchange request fails.
    async fn platform_session_token(&self) -> Result<SecretString> {
        let credential = self.platform_credential().ok_or_else(|| {
            ReleaseServerError::from("`wyrd-server setup` disclosed no platform credential")
        })?;
        let response = reqwest::Client::new()
            .post(format!("{}/auth/platform/token", server_url()))
            .form(&[
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:token-exchange",
                ),
                ("subject_token", credential.expose_secret()),
                ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
            ])
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ReleaseServerError::Server(format!(
                "POST /auth/platform/token returned {status}: {body}"
            )));
        }
        let token: wyrd_spec::auth::TokenResponse = response.json().await?;
        Ok(SecretString::from(token.access_token.expose().to_owned()))
    }

    /// Sends one authenticated POST request to a `#[cfg(feature = "bench")]`
    /// platform benchmark control endpoint on this server.
    ///
    /// # Errors
    /// Returns an error if platform authentication fails, the transport fails,
    /// or the server returns a non-success HTTP status.
    async fn bench_post<S, D>(&self, path: &str, body: Option<&S>) -> Result<D>
    where
        S: serde::Serialize + Sync,
        D: serde::de::DeserializeOwned,
    {
        let token = self.platform_session_token().await?;
        let mut request = reqwest::Client::new()
            .post(format!("{}{path}", server_url()))
            .header(
                "X-Wyrd-Access-Token",
                format!("Bearer {}", token.expose_secret()),
            );
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ReleaseServerError::Server(format!(
                "POST {path} returned {status}: {text}"
            )));
        }
        Ok(response.json().await?)
    }

    /// Stages every writable Scribe row on this server without publishing.
    ///
    /// # Errors
    /// Returns an error if the benchmark control route fails or is absent.
    pub async fn stage_scribe(&self) -> Result<u64> {
        #[derive(serde::Deserialize)]
        struct Staged {
            rows_staged: u64,
        }
        let reply: Staged = self
            .bench_post::<(), _>("/platform/benchmark/scribe/stage", None)
            .await?;
        Ok(reply.rows_staged)
    }

    /// Stages, claims, and publishes every Scribe row on this server.
    ///
    /// # Errors
    /// Returns an error if the benchmark control route fails or is absent.
    pub async fn publish_scribe(&self) -> Result<u64> {
        #[derive(serde::Deserialize)]
        struct Published {
            claims_published: u64,
        }
        let reply: Published = self
            .bench_post::<(), _>("/platform/benchmark/scribe/publish", None)
            .await?;
        Ok(reply.claims_published)
    }

    /// Enables Forge compaction on one tenant Iceberg table via the server's
    /// benchmark control route.
    ///
    /// # Errors
    /// Returns an error if the catalog update fails.
    pub async fn enable_compaction(
        &self,
        tenant_id: wyrd_spec::DataTenantId,
        namespace: &str,
        table: &str,
        trigger_snapshot_count: u64,
        skip_if_single_file: bool,
    ) -> Result<EnableCompactionReply> {
        #[derive(serde::Serialize)]
        struct Body<'a> {
            tenant_id: wyrd_spec::DataTenantId,
            namespace: &'a str,
            table: &'a str,
            trigger_snapshot_count: u64,
            skip_if_single_file: bool,
        }
        self.bench_post(
            "/platform/benchmark/compaction/enable",
            Some(&Body {
                tenant_id,
                namespace,
                table,
                trigger_snapshot_count,
                skip_if_single_file,
            }),
        )
        .await
    }

    /// Queries the current Iceberg snapshot id and data-file count of one
    /// tenant table via the server's benchmark control route.
    ///
    /// # Errors
    /// Returns an error if the catalog read fails.
    pub async fn compaction_status(
        &self,
        tenant_id: wyrd_spec::DataTenantId,
        namespace: &str,
        table: &str,
    ) -> Result<CompactionStatusReply> {
        #[derive(serde::Serialize)]
        struct Body<'a> {
            tenant_id: wyrd_spec::DataTenantId,
            namespace: &'a str,
            table: &'a str,
        }
        self.bench_post(
            "/platform/benchmark/compaction/status",
            Some(&Body {
                tenant_id,
                namespace,
                table,
            }),
        )
        .await
    }

    /// Inspects sealed Vortex files on this server's local store via the
    /// server's benchmark control route.
    ///
    /// # Errors
    /// Returns an error if any Vortex file cannot be opened or inspected.
    pub async fn inspect_vortex(&self, paths: &[PathBuf]) -> Result<Vec<VortexFileSummary>> {
        #[derive(serde::Serialize)]
        struct Body {
            paths: Vec<String>,
        }
        #[derive(serde::Deserialize)]
        struct Reply {
            files: Vec<VortexFileSummary>,
        }
        let body = Body {
            paths: paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        };
        let reply: Reply = self
            .bench_post("/platform/benchmark/vortex/inspect", Some(&body))
            .await?;
        Ok(reply.files)
    }

    /// Seeds a custom tenant role via the server's benchmark control route.
    ///
    /// # Errors
    /// Returns an error if inserting the role fails.
    pub async fn seed_tenant_role(
        &self,
        tenant_id: wyrd_spec::DataTenantId,
        role_name: &str,
        permissions: &serde_json::Value,
    ) -> Result<()> {
        #[derive(serde::Serialize)]
        struct Body<'a> {
            tenant_id: wyrd_spec::DataTenantId,
            role_name: &'a str,
            permissions: &'a serde_json::Value,
        }
        let _: serde_json::Value = self
            .bench_post(
                "/platform/benchmark/tenant/seed-role",
                Some(&Body {
                    tenant_id,
                    role_name,
                    permissions,
                }),
            )
            .await?;
        Ok(())
    }

    /// Every tenant `setup` provisioned, in order.
    pub fn tenants(&self) -> &[SetupTenant] {
        &self.tenants
    }

    /// The `file://` store the server publishes into.
    pub fn storage_dir(&self) -> PathBuf {
        self.storage_override
            .clone()
            .unwrap_or_else(|| self.root.path().join("storage"))
    }

    /// The standard counters, gauges, and histogram counts of one benchmark
    /// snapshot ([`Self::timings`]), keyed as series: the benchmark server
    /// runs no Prometheus recorder or exposition.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot cannot be read or is incomplete
    /// ([`Metrics::of_snapshot`]).
    pub async fn metrics(&self) -> Result<Metrics> {
        Ok(Metrics::of_snapshot(&self.timings().await?)?)
    }

    /// The publication and maintenance work the server still holds, from
    /// one benchmark snapshot: Arrow bytes in active and immutable
    /// memtables, live staged members and bytes, outstanding publication
    /// claims, items pending on each outbox, and Forge tasks still running
    /// or failed since start. An L1 case keeps it before teardown, so durable
    /// acknowledgement is never read as finished publication and a failed or
    /// unfinished maintenance task is never hidden.
    ///
    /// # Errors
    ///
    /// Returns the [`Self::metrics`] failure.
    pub async fn outstanding(&self) -> Result<serde_json::Value> {
        let metrics = self.metrics().await?;
        let sum = |family: &str| metrics.sum(family, &[]);
        Ok(serde_json::json!({
            "memtable_bytes": sum("bifrost_scribe_active_memtable_bytes")
                + sum("bifrost_scribe_immutable_memtable_bytes"),
            "staged_members": sum("bifrost_scribe_staging_live_members"),
            "staged_bytes": sum("bifrost_scribe_staging_live_bytes"),
            "outstanding_claims": sum("bifrost_scribe_staging_outstanding_claims"),
            "outbox_pending": sum("outbox_pending"),
            "forge_active_tasks": sum("bifrost_forge_active_tasks"),
            "forge_task_failures": sum("bifrost_forge_task_failures_total"),
        }))
    }

    /// Reads the server's cumulative benchmark snapshot, its timings and
    /// standard metrics, from the loopback metrics listener of the benchmark
    /// recorder that serving installs.
    ///
    /// # Errors
    ///
    /// Returns an error when the endpoint does not answer 200 with a
    /// snapshot.
    pub async fn timings(&self) -> Result<wyrd_benchmark::BenchmarkSnapshot> {
        let url = format!("http://127.0.0.1:{}/benchmark/snapshot", metrics_port());
        Ok(reqwest::get(url).await?.error_for_status()?.json().await?)
    }

    /// The loopback URL a `bench` build serves its heap profile at, which
    /// [`crate::profile::HeapProfiler`] starts and reads.
    #[must_use]
    pub fn heap_profile_url(&self) -> String {
        format!("http://127.0.0.1:{}/benchmark/heap", metrics_port())
    }

    /// Microseconds of user plus system CPU the server process has used so
    /// far, or `None` once it is gone or unreadable, so a lost process never
    /// reads as idle.
    pub fn cpu_usec(&self) -> Option<u64> {
        self.pid().and_then(os::process_cpu_usec)
    }

    /// Starts sampling the server's resident memory for one window, or
    /// `None` once it was stopped.
    pub fn memory_peak(&self) -> Option<PeakSampler> {
        self.pid().map(PeakSampler::start)
    }

    /// The CPU microseconds the server's live worker children have used, or
    /// `None` once it was stopped. Exited workers are in the server's
    /// [`PROCESS_REAPED_CHILDREN_CPU_SECONDS`] instead.
    ///
    /// [`PROCESS_REAPED_CHILDREN_CPU_SECONDS`]: crate::capacity::PROCESS_REAPED_CHILDREN_CPU_SECONDS
    pub fn worker_cpu_usec(&self) -> Option<u64> {
        self.pid().and_then(os::children_cpu_usec)
    }

    /// Starts sampling the summed resident memory of the server's worker
    /// children for one window, or `None` once it was stopped.
    pub fn worker_memory_peak(&self) -> Option<PeakSampler> {
        self.pid().map(PeakSampler::children)
    }

    /// The server's resident memory now, bytes, or `None` once it is gone
    /// or unreadable.
    pub fn resident_memory(&self) -> Option<u64> {
        self.memory_peak()?
            .finish()
            .ok()
            .map(|readings| readings.opening)
    }

    /// Sends `SIGTERM`, as `Ctrl-C` in the guide does, waits for a clean
    /// exit, and copies the server log to `log`. Returns the seconds the exit
    /// took. The wait yields, so the caller's client connections keep being
    /// driven and close while the server drains them, on any runtime.
    ///
    /// # Errors
    ///
    /// Returns an error when the process exits unsuccessfully or outlives
    /// [`STOP_GRACE`] (it is then killed), or the log cannot be copied.
    pub async fn stop(mut self, log: &Path) -> Result<f64> {
        let started = Instant::now();
        let result = self.terminate().await;
        std::fs::copy(self.root.path().join("server.log"), log)?;
        result.map(|()| started.elapsed().as_secs_f64())
    }

    /// Signals the process and reaps it.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsuccessful exit or a kill after the grace.
    async fn terminate(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        Command::new("kill")
            .args(["-s", "TERM", &child.id().to_string()])
            .status()?;
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("wyrd-server exited with {status}").into())
                };
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        child.kill()?;
        child.wait()?;
        Err(format!("wyrd-server did not exit within {}s", STOP_GRACE.as_secs()).into())
    }

    /// Polls `/readyz` until it answers 200, failing if the process exits.
    ///
    /// # Errors
    ///
    /// Returns an error when the process exits, carrying the last lines of
    /// its log, or the timeout passes, carrying the last `/readyz` body,
    /// which names each unready check.
    async fn await_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut last = String::new();
        while Instant::now() < deadline {
            if let Some(child) = self.child.as_mut()
                && let Some(status) = child.try_wait()?
            {
                let log = std::fs::read_to_string(self.root.path().join("server.log"))
                    .unwrap_or_default();
                let tail: Vec<&str> = log.lines().rev().take(20).collect();
                return Err(format!(
                    "wyrd-server exited during boot with {status}; log tail:\n{}",
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                )
                .into());
            }
            if let Ok(response) = reqwest::get(format!("{}/readyz", server_url())).await {
                if response.status().is_success() {
                    return Ok(());
                }
                last = response.text().await.unwrap_or_default();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!("wyrd-server never reported ready; last probe body: {last}").into())
    }
}

impl Drop for LocalServer {
    /// Kills and reaps the server when [`LocalServer::stop`] was not reached.
    /// That only happens when the caller failed, so the working directory
    /// and its `server.log` are kept and their path printed for diagnosis.
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            self.root.disable_cleanup(true);
            eprintln!(
                "wyrd-server stopped abnormally; its log is kept at {}",
                self.root.path().join("server.log").display()
            );
        }
    }
}

/// Per-bound increase between two cumulative bucket readings; a bound absent
/// from `before` counts from zero.
fn deltas(before: &[(f64, f64)], after: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let prior = |bound: f64| {
        before
            .iter()
            .find(|(b, _)| b.to_bits() == bound.to_bits())
            .map_or(0.0, |(_, count)| *count)
    };
    after
        .iter()
        .map(|(bound, count)| (*bound, count - prior(*bound)))
        .collect()
}

/// A production Prometheus histogram, used by metrics contract tests.
/// Benchmark latency distributions live in `wyrd-benchmark`.
#[derive(Debug, Default, Clone)]
pub struct Histogram {
    /// Cumulative `le` buckets.
    pub buckets: Vec<(f64, f64)>,
    /// Observed seconds.
    pub sum: f64,
    /// Observations.
    pub count: f64,
}

impl Histogram {
    /// The histogram of every `family` series whose labels contain each of
    /// `labels` in one scrape, summed across those series.
    #[must_use]
    pub fn read(metrics: &Metrics, family: &str, labels: &[&str]) -> Self {
        Self {
            buckets: metrics.buckets(family, labels),
            sum: metrics.sum(&format!("{family}_sum"), labels),
            count: metrics.sum(&format!("{family}_count"), labels),
        }
    }

    /// The observations `after` added to `self`; a bucket bound or series
    /// absent from `self` counts from zero.
    #[must_use]
    pub fn since(&self, after: &Self) -> Self {
        Self {
            buckets: deltas(&self.buckets, &after.buckets),
            sum: after.sum - self.sum,
            count: after.count - self.count,
        }
    }

    /// Exact mean, seconds, from `_sum` / `_count`, or `None` without
    /// observations.
    #[must_use]
    pub fn mean(&self) -> Option<f64> {
        (self.count > 0.0).then(|| self.sum / self.count)
    }
}

/// Every series of one read and its value: a production `/metrics`
/// exposition, or a benchmark snapshot's standard metrics.
pub struct Metrics(BTreeMap<String, f64>);

impl Metrics {
    /// The standard metrics of a benchmark `snapshot` as series: each
    /// counter's total, each gauge's value, and each histogram's
    /// observation count as `<family>_count`, labelled as Prometheus names
    /// them. Histogram distributions are read from the snapshot itself. A
    /// family the server never emitted is absent and sums to zero.
    ///
    /// # Errors
    ///
    /// Returns why the snapshot is incomplete evidence: its bounds dropped
    /// an observation, so a series may be absent, or a series refused an
    /// update, so its value may be stale. Either would read as a settled
    /// zero.
    pub fn of_snapshot(
        snapshot: &wyrd_benchmark::BenchmarkSnapshot,
    ) -> std::result::Result<Self, String> {
        if snapshot.dropped > 0 {
            return Err(format!(
                "the server's series bounds dropped {} observations, so its metrics are incomplete",
                snapshot.dropped
            ));
        }
        if let Some(refused) = snapshot.metrics.iter().find(|metric| metric.rejected > 0) {
            return Err(format!(
                "metric `{}` refused {} updates, so its value is stale",
                refused.name, refused.rejected
            ));
        }
        Ok(Self(
            snapshot
                .metrics
                .iter()
                .map(|metric| {
                    let (suffix, value) = match &metric.value {
                        wyrd_benchmark::MetricValue::Counter { total } => ("", *total as f64),
                        wyrd_benchmark::MetricValue::Gauge { value, .. } => ("", *value),
                        wyrd_benchmark::MetricValue::Histogram { count, .. } => {
                            ("_count", *count as f64)
                        }
                    };
                    let labels: Vec<String> = metric
                        .labels
                        .iter()
                        .map(|(label, value)| format!("{label}=\"{value}\""))
                        .collect();
                    let series = if labels.is_empty() {
                        format!("{}{suffix}", metric.name)
                    } else {
                        format!("{}{suffix}{{{}}}", metric.name, labels.join(","))
                    };
                    (series, value)
                })
                .collect(),
        ))
    }

    /// Parses a Prometheus text exposition, skipping comments: a production
    /// server's `/metrics` in its metrics contract tests, or literal text in
    /// tests of scrape consumers. A benchmark reads [`Self::of_snapshot`].
    pub fn parse(exposition: &str) -> Self {
        Self(
            exposition
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter_map(|line| {
                    let (series, value) = line.rsplit_once(' ')?;
                    Some((series.to_owned(), value.parse().ok()?))
                })
                .collect(),
        )
    }

    /// The value of one `series`, named and labelled as Prometheus renders
    /// it, or `None` when the server never emitted it, so an unread counter
    /// never reads as zero.
    #[must_use]
    pub fn value(&self, series: &str) -> Option<f64> {
        self.0.get(series).copied()
    }

    /// Sums every series of `family` whose labels contain each of `labels`;
    /// an absent family reads as zero.
    pub fn sum(&self, family: &str, labels: &[&str]) -> f64 {
        self.0
            .iter()
            .filter(|(series, _)| {
                series.strip_prefix(family).is_some_and(|rest| {
                    (rest.is_empty() || rest.starts_with('{'))
                        && labels.iter().all(|label| rest.contains(label))
                })
            })
            .map(|(_, value)| value)
            .sum()
    }

    /// Every series of `family`, summed by the value of its `label`, so one
    /// scrape lists a labeled counter family without naming its members.
    pub fn by_label(&self, family: &str, label: &str) -> BTreeMap<String, f64> {
        let prefix = format!("{family}{{");
        let key = format!("{label}=\"");
        let mut values = BTreeMap::new();
        for (series, value) in &self.0 {
            let Some(value_of) = series
                .strip_prefix(&prefix)
                .and_then(|rest| rest.split(&key).nth(1))
                .and_then(|tail| tail.split('"').next())
            else {
                continue;
            };
            *values.entry(value_of.to_owned()).or_default() += value;
        }
        values
    }

    /// The cumulative `le` buckets of histogram `family`, summed across every
    /// series whose labels contain each of `labels`, in ascending bound
    /// order; `+Inf` reads as infinity.
    pub fn buckets(&self, family: &str, labels: &[&str]) -> Vec<(f64, f64)> {
        let mut buckets: BTreeMap<u64, (f64, f64)> = BTreeMap::new();
        let prefix = format!("{family}_bucket{{");
        for (series, value) in &self.0 {
            let Some(rest) = series.strip_prefix(&prefix) else {
                continue;
            };
            if !labels.iter().all(|label| rest.contains(label)) {
                continue;
            }
            let Some(bound) = rest
                .split("le=\"")
                .nth(1)
                .and_then(|tail| tail.split('"').next())
                .and_then(|bound| match bound {
                    "+Inf" => Some(f64::INFINITY),
                    finite => finite.parse::<f64>().ok(),
                })
            else {
                continue;
            };
            buckets.entry(bound.to_bits()).or_insert((bound, 0.0)).1 += value;
        }
        let mut sorted: Vec<(f64, f64)> = buckets.into_values().collect();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
        sorted
    }
}

/// Runs `wyrd-server setup` for tenant `slug` against the serving replica,
/// presenting `platform` as `WYRD_PLATFORM_CREDENTIAL` once one is known.
///
/// Returns the provisioned tenant and the platform credential this run
/// disclosed, which only the deployment's first `setup` prints.
///
/// # Errors
///
/// Returns an error when `setup` fails or prints no tenant id or admin
/// credential.
async fn setup_tenant(
    binary: &Path,
    workdir: &Path,
    storage_url: &str,
    env: &[(&str, &str)],
    slug: &str,
    platform: Option<SecretString>,
) -> Result<(SetupTenant, Option<SecretString>)> {
    let mut setup = operator(binary, workdir, storage_url, env);
    setup.args([
        "setup",
        "--tenant",
        slug,
        "--admin-username",
        BENCH_ADMIN_USERNAME,
        "--admin-password-stdin",
    ]);
    if bench_http_port() != 8080 {
        setup.args(["--server", &server_url()]);
    }
    if let Some(credential) = &platform {
        setup.env("WYRD_PLATFORM_CREDENTIAL", credential.expose_secret());
    }
    let printed = OperatorRun::spawn(
        &mut setup,
        &workdir.join(format!("setup-{slug}.stderr")),
        Some(BENCH_ADMIN_PASSWORD),
    )?
    .finish()
    .await?;
    let field = |name: &str| {
        printed
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(|value| value.trim().to_owned())
            .ok_or_else(|| format!("`wyrd-server setup --tenant {slug}` printed no {name}"))
    };
    let disclosed = printed
        .lines()
        .find(|line| line.starts_with("wyrd_global_"))
        .map(|line| SecretString::from(line.to_owned()));
    Ok((
        SetupTenant {
            slug: slug.to_owned(),
            tenant_id: field("tenant_id: ")?,
            api_key: SecretString::from(field("admin_credential: ")?),
        },
        disclosed,
    ))
}

/// A command running `program` as the operator would: in `workdir`,
/// publishing to `storage_url`, at the server's default pool size, with `env`
/// added and benchmark-only serving flags stripped.
fn operator(program: &Path, workdir: &Path, storage_url: &str, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(workdir)
        .env("WYRD_STORAGE_URL", storage_url)
        .env_remove("WYRD_DB_MAX_CONNECTIONS")
        .env_remove("WYRD_DB_MAX_CONNECTIONS_VALA")
        .envs(env.iter().copied())
        .env_remove("WYRD_METRICS_BENCHMARK_SNAPSHOT")
        .env_remove(wyrd_benchmark::allocation::TRACKING_ENV);
    command
}

/// Builds the serving `wyrd-server` command from [`operator`] (`&[]` env) with
/// derived bind and CPU/memory defaults applied before explicit `env` overrides.
fn build_launch_command(
    binary: &Path,
    workdir: &Path,
    storage_url: &str,
    (cpu, mem): (Option<&str>, Option<&str>),
    env: &[(&str, &str)],
) -> Command {
    let mut cmd = operator(binary, workdir, storage_url, &[]);
    let port = bench_http_port();
    if port != 8080 {
        cmd.env("WYRD_SERVER_BIND", format!("127.0.0.1:{port}"))
            .env(
                "WYRD_GRPC_BIND",
                format!("127.0.0.1:{}", port.saturating_add(2)),
            );
    }
    cmd.env_remove("WYRD_BIFROST_EFFECTIVE_CPU")
        .env_remove("WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES");
    if let Some(v) = cpu {
        cmd.env("WYRD_BIFROST_EFFECTIVE_CPU", v);
    }
    if let Some(v) = mem {
        cmd.env("WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES", v);
    }
    cmd.envs(env.iter().copied());
    cmd
}

/// One operator subcommand (`migrate`, `setup`) the harness owns until it
/// exits, so a caller's deadline can stop it instead of waiting on it.
///
/// Stdout goes to an unlinked file, since `setup` prints credentials, and
/// stderr to a file the caller names, kept for diagnosis; neither can fill a
/// pipe and stall the child.
struct OperatorRun {
    /// The running child until it is reaped.
    child: Option<Child>,
    /// The program and arguments, for failure messages; never the
    /// environment, which carries credentials.
    command: String,
    /// The child's stdout.
    stdout: File,
    /// Where the child's stderr lands.
    stderr: PathBuf,
}

impl OperatorRun {
    /// Spawns `command` with stdout to an unlinked file and stderr to
    /// `stderr`, writing `input` as its one line of stdin when given and
    /// closing stdin otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error when either file cannot be created, the command
    /// cannot spawn, or `input` cannot be written.
    fn spawn(command: &mut Command, stderr: &Path, input: Option<&str>) -> Result<Self> {
        let stdout = tempfile::tempfile()?;
        let mut child = command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(stdout.try_clone()?)
            .stderr(File::create(stderr)?)
            .spawn()?;
        let pipe = child.stdin.take();
        let run = Self {
            child: Some(child),
            command: std::iter::once(command.get_program())
                .chain(command.get_args())
                .map(|part| part.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            stdout,
            stderr: stderr.to_path_buf(),
        };
        // Owned before the write, so a failed write kills and reaps the child.
        if let (Some(input), Some(mut pipe)) = (input, pipe) {
            writeln!(pipe, "{input}")?;
        }
        Ok(run)
    }

    /// Waits for the child to exit, polling so the future yields, and
    /// returns its stdout.
    ///
    /// # Errors
    ///
    /// Returns an error carrying its stderr when it exits unsuccessfully, or
    /// an IO error waiting on it or reading its output.
    ///
    /// # Cancellation
    ///
    /// Dropping the future at a yield drops `self`, whose `Drop` kills and
    /// reaps the child; whatever it already wrote stays written.
    async fn finish(mut self) -> Result<String> {
        loop {
            let child = self.child.as_mut().ok_or("operator command was reaped")?;
            if let Some(status) = child.try_wait()? {
                self.child = None;
                if !status.success() {
                    return Err(format!(
                        "{} exited with {status}: {}",
                        self.command,
                        std::fs::read_to_string(&self.stderr).unwrap_or_default()
                    )
                    .into());
                }
                let mut printed = String::new();
                self.stdout.rewind()?;
                self.stdout.read_to_string(&mut printed)?;
                return Ok(printed);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for OperatorRun {
    /// Kills and reaps a child that [`OperatorRun::finish`] did not see exit,
    /// which only happens when its caller stopped waiting, and prints its
    /// stderr so the stop is diagnosable.
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!(
                "{} stopped before it exited; its stderr ({}):\n{}",
                self.command,
                self.stderr.display(),
                std::fs::read_to_string(&self.stderr).unwrap_or_default()
            );
        }
    }
}

/// Resolves the effective `(vcpus, memory_bytes)` pod budget from the exact
/// same environment contract [`LocalServer::launch`] applies when spawning
/// `wyrd-server`.
#[must_use]
pub fn effective_pod_budget(host: &Host) -> (usize, u64) {
    let use_native = std::env::var("WYRD_USE_NATIVE_RESOURCES").ok();
    let cpu_limit = std::env::var("WYRD_CPU_LIMIT").ok();
    let effective_cpu = std::env::var("WYRD_BIFROST_EFFECTIVE_CPU").ok();
    let mem_limit = std::env::var("WYRD_MEMORY_LIMIT_BYTES").ok();
    let process_mem_limit = std::env::var("WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES").ok();
    let (resolved_cpu, resolved_mem) = resolve_resource_limits(
        use_native.as_deref(),
        cpu_limit.as_deref(),
        effective_cpu.as_deref(),
        mem_limit.as_deref(),
        process_mem_limit.as_deref(),
        host.memory_bytes,
    );
    let vcpus = resolved_cpu
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(host.cpus);
    let mem_bytes = resolved_mem
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(host.memory_bytes);
    (vcpus, mem_bytes)
}

/// Resolves the `(WYRD_BIFROST_EFFECTIVE_CPU, WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES)`
/// pair to pass to `wyrd-server`.
///
/// When `use_native` is `"1"` or `"true"` (case-insensitive), returns
/// `(None, None)` so `wyrd-server` auto-detects native host resources.
/// Otherwise prefers non-empty `effective_cpu` / `cpu_limit` and
/// `process_mem_limit` / `mem_limit`, falling back to [`SERVER_VCPUS`] and
/// `SERVER_MEMORY_BYTES.min(host_memory_bytes)`.
fn resolve_resource_limits(
    use_native: Option<&str>,
    cpu_limit: Option<&str>,
    effective_cpu: Option<&str>,
    mem_limit: Option<&str>,
    process_mem_limit: Option<&str>,
    host_memory_bytes: u64,
) -> (Option<String>, Option<String>) {
    let native = use_native
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if native {
        return (None, None);
    }
    let non_empty = |val: Option<&str>| {
        val.map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let cpu = non_empty(effective_cpu)
        .or_else(|| non_empty(cpu_limit))
        .unwrap_or_else(|| SERVER_VCPUS.to_string());
    let mem = non_empty(process_mem_limit)
        .or_else(|| non_empty(mem_limit))
        .unwrap_or_else(|| SERVER_MEMORY_BYTES.min(host_memory_bytes).to_string());
    (Some(cpu), Some(mem))
}

#[cfg(test)]
mod tests {
    use super::Metrics;

    /// A benchmark snapshot of `metrics` that refused `dropped` series.
    fn snapshot(
        metrics: Vec<wyrd_benchmark::MetricSnapshot>,
        dropped: u64,
    ) -> wyrd_benchmark::BenchmarkSnapshot {
        wyrd_benchmark::BenchmarkSnapshot {
            process: "p".to_owned(),
            pid: 1,
            taken_ns: 0,
            method: wyrd_benchmark::Method::current(),
            series: Vec::new(),
            scans: Vec::new(),
            metrics,
            dropped,
            invalid_labels: 0,
        }
    }

    /// One `name` series labelled `labels` holding `value`, `rejected`
    /// updates refused.
    fn metric(
        name: &str,
        labels: &[(&str, &str)],
        rejected: u64,
        value: wyrd_benchmark::MetricValue,
    ) -> wyrd_benchmark::MetricSnapshot {
        wyrd_benchmark::MetricSnapshot {
            name: name.to_owned(),
            labels: labels
                .iter()
                .map(|(label, value)| ((*label).to_owned(), (*value).to_owned()))
                .collect(),
            rejected,
            value,
        }
    }

    /// A complete snapshot keeps every counter, gauge, and histogram count
    /// and reads a never-emitted family as zero; one whose bounds dropped a
    /// series, or whose gauge refused an update, is not evidence of a
    /// settled server, since the absent or stale gauge would read as zero.
    ///
    /// # Panics
    ///
    /// Panics when a complete snapshot loses a value or an incomplete one
    /// converts.
    #[test]
    fn snapshot_conversion_rejects_incomplete_metric_evidence() {
        let backlog = |rejected| {
            metric(
                "outbox_pending",
                &[("outbox", "scribe")],
                rejected,
                wyrd_benchmark::MetricValue::Gauge {
                    value: 0.0,
                    peak: 4.0,
                },
            )
        };
        let healthy = vec![
            metric(
                "writes_total",
                &[("outcome", "ok")],
                0,
                wyrd_benchmark::MetricValue::Counter { total: 7 },
            ),
            backlog(0),
            metric(
                "write_seconds",
                &[],
                0,
                wyrd_benchmark::MetricValue::Histogram {
                    unit: wyrd_benchmark::HistogramUnit::Nanoseconds,
                    count: 3,
                    buckets: wyrd_benchmark::Buckets::default(),
                },
            ),
        ];
        let metrics = Metrics::of_snapshot(&snapshot(healthy.clone(), 0)).expect("complete");
        assert_eq!(metrics.sum("writes_total", &["outcome=\"ok\""]), 7.0);
        assert_eq!(metrics.sum("outbox_pending", &["outbox=\"scribe\""]), 0.0);
        assert_eq!(metrics.sum("write_seconds_count", &[]), 3.0);
        assert_eq!(metrics.sum("never_emitted_total", &[]), 0.0);

        let dropped = Metrics::of_snapshot(&snapshot(Vec::new(), 1));
        assert!(
            dropped.is_err_and(|error| error.contains("dropped")),
            "a dropped registration leaves its backlog gauge absent"
        );
        let mut stale = healthy;
        stale[1] = backlog(1);
        assert!(
            Metrics::of_snapshot(&snapshot(stale, 0))
                .is_err_and(|error| error.contains("outbox_pending")),
            "a refused update leaves its gauge stale"
        );
    }

    /// Series of one family sum across label sets; other families and
    /// same-prefix families do not leak in.
    ///
    /// # Panics
    ///
    /// Panics when the sum includes the wrong series.
    #[test]
    fn metrics_sum_selects_family_and_labels() {
        let metrics = Metrics::parse(
            "# HELP x\noracle_queries_queued{class=\"a\"} 3\noracle_queries_queued{class=\"b\"} 4\n\
             oracle_queries_queued_total 100\nslots{kind=\"limit\"} 8\nslots{kind=\"used\"} 2\n",
        );
        assert_eq!(metrics.sum("oracle_queries_queued", &[]), 7.0);
        assert_eq!(metrics.sum("slots", &["kind=\"limit\""]), 8.0);
        assert_eq!(metrics.sum("absent", &[]), 0.0);
    }

    /// A labeled family groups by the label's value; a same-prefix family
    /// stays out.
    ///
    /// # Panics
    ///
    /// Panics when a value is grouped under the wrong label value.
    #[test]
    fn metrics_by_label_groups_one_family() {
        let metrics = Metrics::parse(
            "p_total{event=\"Oracle.cut_read\"} 3\np_total{event=\"FilterExec.output_rows\",x=\"1\"} 4\n\
             p_total{event=\"FilterExec.output_rows\",x=\"2\"} 1\np_total_extra{event=\"z\"} 9\n",
        );
        let grouped = metrics.by_label("p_total", "event");
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped.get("Oracle.cut_read"), Some(&3.0));
        assert_eq!(grouped.get("FilterExec.output_rows"), Some(&5.0));
    }

    /// Histogram buckets sum across matching series in bound order, `+Inf`
    /// last, and other label sets stay out.
    ///
    /// # Panics
    ///
    /// Panics when a bucket is missing, misordered, or misattributed.
    #[test]
    fn metrics_buckets_merge_matching_series_in_bound_order() {
        let metrics = Metrics::parse(
            "w_bucket{origin=\"a\",le=\"+Inf\"} 5\nw_bucket{origin=\"a\",le=\"0.5\"} 2\n\
             w_bucket{origin=\"b\",le=\"0.5\"} 1\nw_bucket{origin=\"b\",le=\"+Inf\"} 1\n\
             w_bucket{origin=\"c\",le=\"0.5\"} 9\nw_count{origin=\"a\"} 5\n",
        );
        assert_eq!(
            metrics.buckets("w", &["origin=\"a\""]),
            vec![(0.5, 2.0), (f64::INFINITY, 5.0)]
        );
        let ab: Vec<(f64, f64)> = metrics.buckets("w", &[]).into_iter().collect();
        assert_eq!(ab, vec![(0.5, 12.0), (f64::INFINITY, 6.0)]);
    }

    /// Resource limits honor native auto-detection when
    /// `WYRD_USE_NATIVE_RESOURCES` is set, respect explicit environment caps,
    /// and otherwise fall back to the default pod shape.
    ///
    /// # Panics
    ///
    /// Panics when any resolution mode returns unexpected CPU or memory limits.
    #[test]
    fn resolve_resource_limits_handles_native_env_and_defaults() {
        use super::{SERVER_MEMORY_BYTES, SERVER_VCPUS, resolve_resource_limits};

        let host_mem = 64 * (1_u64 << 30);

        assert_eq!(
            resolve_resource_limits(
                Some("1"),
                Some("8"),
                Some("4"),
                Some("1024"),
                None,
                host_mem
            ),
            (None, None)
        );
        assert_eq!(
            resolve_resource_limits(Some("true"), None, None, None, None, host_mem),
            (None, None)
        );
        assert_eq!(
            resolve_resource_limits(None, Some("8"), None, Some("17179869184"), None, host_mem),
            (Some("8".to_owned()), Some("17179869184".to_owned()))
        );
        assert_eq!(
            resolve_resource_limits(
                None,
                Some("8"),
                Some("12"),
                Some("17179869184"),
                Some("21474836480"),
                host_mem,
            ),
            (Some("12".to_owned()), Some("21474836480".to_owned()))
        );
        assert_eq!(
            resolve_resource_limits(None, None, None, None, None, host_mem),
            (
                Some(SERVER_VCPUS.to_string()),
                Some(SERVER_MEMORY_BYTES.to_string()),
            )
        );
        let small_host_mem = 8 * (1_u64 << 30);
        assert_eq!(
            resolve_resource_limits(None, None, None, None, None, small_host_mem),
            (
                Some(SERVER_VCPUS.to_string()),
                Some(small_host_mem.to_string()),
            )
        );
    }

    /// Operator commands strip benchmark-only serving flags; serving commands
    /// strip inherited tracking unless passed and apply `env` after defaults.
    #[test]
    fn command_env_strips_tracking_and_preserves_explicit_overrides() {
        let has = |c: &std::process::Command, k: &str, v: Option<&str>| {
            c.get_envs()
                .any(|(n, x)| n == k && x == v.map(std::ffi::OsStr::new))
        };
        let tr = wyrd_benchmark::allocation::TRACKING_ENV;
        let sn = "WYRD_METRICS_BENCHMARK_SNAPSHOT";
        let cpu = "WYRD_BIFROST_EFFECTIVE_CPU";
        let mem = "WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES";
        let alloc = [(tr, "1"), (sn, "1")];
        let op = super::operator("s".as_ref(), ".".as_ref(), "file:///s", &alloc);
        assert!(has(&op, tr, None) && has(&op, sn, None));
        let srv = |e: &[(&str, &str)]| {
            super::build_launch_command(
                "s".as_ref(),
                ".".as_ref(),
                "file:///s",
                (Some("16"), Some("32")),
                e,
            )
        };
        let (def, tun) = (srv(&[]), srv(&[(sn, "1"), (cpu, "4"), (mem, "8")]));
        assert!(has(&def, tr, None) && has(&def, sn, None) && has(&srv(&alloc), tr, Some("1")));
        assert!(has(&tun, tr, None) && has(&tun, sn, Some("1")));
        assert!(has(&tun, cpu, Some("4")) && has(&tun, mem, Some("8")));
    }
}
