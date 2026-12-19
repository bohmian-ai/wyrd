//! `wyrd init`: installed-server orchestration for local development and its
//! guided setup handoff. Durable operations remain the installed server's
//! `migrate` and `setup` commands.

use std::collections::HashMap;
use std::io::{IsTerminal as _, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use clap::Args;
use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret as _, SecretBox, SecretString};
use tokio::process::{Child, Command};
use wyrd_client::cards::Cards;
use wyrd_client::config::ClientConfig;
use wyrd_client::environment::Environment;
use wyrd_client::global_config::DevSection;
use wyrd_client::saved_login::{SavedLogins, canonical_origin};
use wyrd_client::{Gateway, GlobalConfig, WyrdClient};
use wyrd_spec::DataTenantId;
use wyrd_spec::gateway::ProviderDeploymentsApply;
use wyrd_spec::ids::TenantSlug;
use wyrd_spec::registry::ListCardsRequest;

use crate::card::OutputFormat;
use crate::client::map_client_error;
use crate::error::WyrdCliError;
use crate::gateway::{AuthoringApply, DeploymentFile, apply_deployments_with};
use crate::mcp::{self, McpHost, McpInstallReport};
use crate::platform::credential::PlatformEndpoint;
use crate::server::{InstalledServer, ServerInstaller, compatible};
#[cfg(unix)]
use crate::terminal::{SavedTerminal, Terminal};

/// Local inputs accepted by both installed CLI projections. Each resolves as
/// argument, canonical environment variable, saved `[dev]` setting, then a
/// terminal prompt; secrets are never accepted as arguments.
#[derive(Debug, Args)]
pub struct InitArgs {
    /// `guided` also starts one coding agent on the setup prompt in this
    /// directory once Wyrd and that agent's MCP connection are ready, then
    /// keeps serving after the agent exits. Name the agent with `--host`, or
    /// choose one installed agent when asked. Needs an interactive terminal.
    #[arg(value_enum, conflicts_with_all = ["format", "non_interactive"])]
    mode: Option<InitMode>,
    /// Tenant to provision on first use; an active tenant is never reissued.
    /// Defaults to the saved tenant, else is asked on a terminal.
    #[arg(long)]
    tenant: Option<TenantSlug>,
    /// Detected MCP hosts to connect; repeat to select several. Interactive
    /// runs offer detected hosts when omitted; scripts select none implicitly.
    #[arg(long = "host", value_enum)]
    hosts: Vec<McpHost>,
    /// Never prompt: report every unresolved input together and exit before
    /// any download, migration, or provisioning.
    #[arg(long)]
    non_interactive: bool,
    /// Loopback HTTP listener; overrides `WYRD_SERVER_BIND` and the saved one.
    #[arg(long, value_name = "ADDR")]
    bind: Option<String>,
    /// Loopback public gRPC listener; overrides `WYRD_GRPC_BIND` and the
    /// saved one.
    #[arg(long, value_name = "ADDR")]
    grpc_bind: Option<String>,
    /// Storage URL without credentials, query, or fragment; overrides
    /// `WYRD_STORAGE_URL` and the saved one.
    #[arg(long, value_name = "URL")]
    storage_url: Option<String>,
    /// Gateway document to apply after readiness, also on restart; its
    /// `local_env` credentials resolve from this process's environment.
    #[arg(long, value_name = "PATH", conflicts_with = "skip_gateway")]
    gateway_file: Option<PathBuf>,
    /// Skip the gateway offer.
    #[arg(long)]
    skip_gateway: bool,
    /// Output encoding. `json` never prompts, prints one single-line readiness
    /// object on stdout once the server is ready and keeps serving, and appends
    /// progress and server output to the diagnostic log it names.
    #[arg(long, default_value_t)]
    format: OutputFormat,
    /// Print this release's setup prompt and exit. Reads no configuration,
    /// contacts no server, changes nothing, and accepts no setup option.
    #[arg(long, exclusive = true)]
    print_prompt: bool,
}

/// The optional `wyrd init` mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum InitMode {
    /// Start the selected coding agent on the setup prompt after readiness.
    Guided,
}

/// Effective local deployment inputs, resolved once before any side effect,
/// supplied unchanged to every server child, and saved for restarts.
struct DevInputs {
    /// Migration-owner PostgreSQL URL (`WYRD_DATABASE_URL`).
    database: SecretString,
    /// Optional separate platform URL (`WYRD_PLATFORM_DATABASE_URL`).
    platform_database: Option<SecretString>,
    /// Tenant provisioned and served.
    tenant: TenantSlug,
    /// Loopback HTTP listener.
    bind: SocketAddr,
    /// Loopback public gRPC listener.
    grpc: SocketAddr,
    /// Loopback listener of the UI's Node BFF (`WYRD_UI_BIND`);
    /// `http://{ui}` is the browser's public origin.
    ui: SocketAddr,
    /// Effective `WYRD_STORAGE_URL`.
    storage_url: String,
    /// Effective absolute `WYRD_BIFROST_DATA_DIR`.
    bifrost: PathBuf,
    /// Explicitly requested gateway document, already resolved locally.
    gateway: Option<ProviderDeploymentsApply>,
    /// Whether questions may be asked on the invoking terminal.
    interactive: bool,
    /// Whether to offer detected provider keys: a fresh interactive setup
    /// without `--gateway-file` or `--skip-gateway`.
    offer_gateway: bool,
    /// Whether an earlier run already completed setup for the saved
    /// deployment: its key and an endpoint are saved. Startup proves the key
    /// against the selected server first, so a listener override still
    /// counts; it suppresses the automatic gateway and host offers.
    configured: bool,
}

/// The production UI's adapter-node entry inside an installed release.
const UI_ENTRY: &str = "ui/build/index.js";

/// Oldest system Node.js major version the bundled UI is built and tested on.
const NODE_MAJOR: u32 = 26;

/// Recovery for an absent, failing, or older system `node`.
const NODE_REQUIRED: &str =
    "install Node.js 26 or newer as `node` on PATH and rerun; no server step has run";

/// The CLI's owned foreground server and production UI, also settled after a
/// failed startup.
struct DevServer {
    /// Verified installation selected without updating an existing release.
    installed: InstalledServer,
    /// Resolved inputs every child receives and restarts reuse.
    inputs: DevInputs,
    /// HTTP endpoint shared by setup, readiness, clients, MCP hosts, and the UI.
    endpoint: String,
    /// Directory holding the retained local `[kms]` key every child
    /// receives as its file backend, in place of any caller-supplied `[kms]`.
    kms_dir: PathBuf,
    /// Serving child retained across readiness, setup, and foreground waiting.
    child: Option<Child>,
    /// UI child started after the server is ready and settled with it.
    ui: Option<Child>,
    /// Coding agent guided setup started, settled before the server and UI.
    agent: Option<Agent>,
    /// Destination of progress notices and both children's output.
    diagnostics: Diagnostics,
}

/// The coding agent `wyrd init guided` started on the terminal it shares.
struct Agent {
    /// The agent process; only this process is ever stopped.
    child: Child,
    /// Terminal attributes from before the agent took the terminal over.
    #[cfg(unix)]
    terminal: SavedTerminal,
}

impl Agent {
    /// Give the terminal back as it was before the agent started.
    fn restore(&self) {
        #[cfg(unix)]
        self.terminal.restore();
    }
}

/// Where `wyrd init` writes progress, notices, and the serving child's
/// output: the terminal in text mode, else an append-only diagnostic log, so
/// JSON mode keeps stdout and stderr for its machine documents.
enum Diagnostics {
    /// Progress on stdout, notices on stderr; the CLI relays each child's
    /// output to them, since a child sharing the CLI's own descriptors may
    /// make them non-blocking, as Node does, and fail the CLI's next write.
    Terminal,
    /// JSON mode's diagnostic log beneath the server directory.
    Log {
        /// Log location, reported in the readiness result and stage errors.
        path: PathBuf,
        /// Append handle shared by notices and the serving child.
        file: std::fs::File,
    },
}

impl Diagnostics {
    /// Select the terminal, else open `<root>/logs/server-dev.log` when
    /// `log` is set: in JSON mode, and in guided mode, whose agent owns the
    /// terminal.
    ///
    /// # Errors
    /// Returns a local-persistence stage error when the log cannot be opened.
    fn open(root: &Path, log: bool) -> Result<Self, WyrdCliError> {
        if !log {
            return Ok(Self::Terminal);
        }
        let path = root.join("logs").join("server-dev.log");
        crate::open_diagnostic_log(&path)
            .map(|file| Self::Log { path, file })
            .map_err(|_| {
                dev_error(
                    "local persistence",
                    "the diagnostic log could not be opened; restore safe permissions on the Wyrd config directory and rerun; nothing has run",
                )
            })
    }

    /// The diagnostic log, when JSON or guided mode writes one.
    fn path(&self) -> Option<&Path> {
        match self {
            Self::Terminal => None,
            Self::Log { path, .. } => Some(path),
        }
    }

    /// Report progress: stdout in text mode, else one log line. A failed log
    /// write is dropped; it never fails startup.
    fn progress(&self, text: &str) {
        match self {
            Self::Terminal => println!("{text}"),
            Self::Log { file, .. } => drop(writeln!(&*file, "{text}")),
        }
    }

    /// Report a notice: stderr in text mode, else one log line.
    fn notice(&self, text: &str) {
        match self {
            Self::Terminal => eprintln!("{text}"),
            Self::Log { file, .. } => drop(writeln!(&*file, "{text}")),
        }
    }

    /// Point a serving child's stdout and stderr at this destination: the
    /// diagnostic log, else pipes that [`Diagnostics::relay`] copies to the
    /// terminal.
    ///
    /// # Errors
    /// Returns a startup stage error when the log handle cannot be shared.
    fn attach(&self, command: &mut Command) -> Result<(), WyrdCliError> {
        match self {
            Self::Terminal => {
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
            }
            Self::Log { file, .. } => {
                let shared = || {
                    file.try_clone().map_err(|_| {
                        dev_error(
                            "startup",
                            "the diagnostic log could not be shared with the server; rerun",
                        )
                    })
                };
                command.stdout(shared()?).stderr(shared()?);
            }
        }
        Ok(())
    }

    /// Copy a terminal-attached `child`'s piped output to the CLI's stdout
    /// and stderr until the child closes it; a log-attached child writes its
    /// own. A failed copy drops the rest of that output and never fails
    /// startup.
    fn relay(&self, child: &mut Child) {
        if !matches!(self, Self::Terminal) {
            return;
        }
        if let Some(mut out) = child.stdout.take() {
            tokio::spawn(
                async move { drop(tokio::io::copy(&mut out, &mut tokio::io::stdout()).await) },
            );
        }
        if let Some(mut err) = child.stderr.take() {
            tokio::spawn(
                async move { drop(tokio::io::copy(&mut err, &mut tokio::io::stderr()).await) },
            );
        }
    }

    /// Attach the diagnostic log to a local-startup stage error.
    fn locate(&self, error: WyrdCliError) -> WyrdCliError {
        match error {
            WyrdCliError::ServerDev {
                stage, recovery, ..
            } => WyrdCliError::ServerDev {
                stage,
                recovery,
                log: self.path().map(Path::to_path_buf),
            },
            other => other,
        }
    }
}

/// `wyrd init`'s readiness: what a fresh client and MCP host use, printed
/// once while the server keeps running in the foreground.
#[derive(serde::Serialize)]
struct DevReady {
    /// Always `true`; a later failure is a separate error document.
    ready: bool,
    /// HTTP endpoint saved for fresh clients.
    endpoint: String,
    /// Public gRPC endpoint saved for fresh clients.
    grpc: String,
    /// Browser origin of the production UI.
    ui: String,
    /// Served tenant.
    tenant: String,
    /// Storage URL without userinfo, query, or fragment.
    storage_url: String,
    /// Absolute Bifrost data directory.
    bifrost_data_dir: PathBuf,
    /// Directory of the saved `config.toml` and protected `credentials.toml`.
    config_dir: Option<PathBuf>,
    /// The tenant's gateway configuration once setup settles.
    gateway: GatewaySummary,
    /// Selected MCP hosts' outcomes; `None` when host setup was skipped.
    mcp: Option<McpInstallReport>,
    /// The diagnostic log of JSON and guided mode.
    log: Option<PathBuf>,
    /// This release's setup prompt, as `wyrd init --print-prompt` prints it.
    setup_prompt: String,
}

impl DevReady {
    /// Print the readiness checklist for a person.
    fn print_text(&self) {
        let files = self
            .config_dir
            .as_deref()
            .map_or_else(String::new, |dir| dir.display().to_string());
        println!(
            "Local Wyrd ready at {} for tenant {}.\n  [ready] HTTP: {}\n  [ready] gRPC: {}\n  [ready] UI: {}\n  [configured] Storage: {}\n  [configured] Bifrost data: {}\n  [saved] Client settings: {files}/config.toml ([client], [dev])\n  [saved] Key and database URLs: {files}/credentials.toml\n  [{}] Gateway: {}\nFresh SDK and CLI processes use these saved settings without exporting a key or endpoint. Press Ctrl-C to stop.",
            self.endpoint,
            self.tenant,
            self.endpoint,
            self.grpc,
            self.ui,
            self.storage_url,
            self.bifrost_data_dir.display(),
            self.gateway.status(),
            self.gateway.detail(),
        );
        if let Some(log) = &self.log {
            println!("  Server output: {}", log.display());
        }
    }
}

/// The tenant's gateway deployments as setup leaves them.
///
/// "Configured" means stored deployments, never a working provider key.
/// Serialized as `"<status>: <detail>"`, the same facts the text checklist
/// prints.
#[derive(Debug, PartialEq, Eq)]
enum GatewaySummary {
    /// This run applied these deployments.
    Applied(Vec<String>),
    /// These deployments were already stored.
    Existing(Vec<String>),
    /// A successful read found no deployments.
    NotConfigured,
    /// The deployments could not be read, so their presence is not known.
    Unknown,
}

impl GatewaySummary {
    /// Summarize a read of the stored deployment names.
    fn read<E>(names: Result<Vec<String>, E>) -> Self {
        match names {
            Ok(names) if names.is_empty() => Self::NotConfigured,
            Ok(names) => Self::Existing(names),
            Err(_) => Self::Unknown,
        }
    }

    /// The checklist marker.
    fn status(&self) -> &'static str {
        match self {
            Self::Applied(_) | Self::Existing(_) => "configured",
            Self::NotConfigured => "not configured",
            Self::Unknown => "unknown",
        }
    }

    /// The deployments, or what to do next.
    fn detail(&self) -> String {
        match self {
            Self::Applied(names) => names.join(", "),
            Self::Existing(names) => format!("{} (existing)", names.join(", ")),
            Self::NotConfigured => {
                "configure it later with wyrd gateway deployment put --file".to_owned()
            }
            Self::Unknown => {
                "the deployments could not be read; inspect wyrd gateway deployment list".to_owned()
            }
        }
    }
}

impl serde::Serialize for GatewaySummary {
    /// The status and detail as one string.
    ///
    /// # Errors
    /// Returns the serializer's error when it cannot write the string.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{}: {}", self.status(), self.detail()))
    }
}

/// The setup prompt labelled with this CLI's release.
fn setup_prompt() -> String {
    wyrd_spec::mcp::setup_prompt(env!("CARGO_PKG_VERSION"))
}

/// `url` without userinfo, query, or fragment, any of which may carry a
/// storage credential.
fn redacted(url: &str) -> String {
    url::Url::parse(url).map_or_else(
        |_| "(unparseable URL)".to_owned(),
        |mut url| {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        },
    )
}

impl InitArgs {
    /// Compose local setup and remain attached until interruption or exit.
    ///
    /// `--print-prompt` prints [`setup_prompt`] before any of that and exits.
    /// `guided` chooses its agent before any side effect and starts it once
    /// setup is ready.
    ///
    /// # Errors
    /// Refuses invalid local inputs, an incomplete active installation (with
    /// its removal recovery), an incompatible release, failed server
    /// operations, unsafe storage, unusable saved credentials, or failed hosts.
    /// Committed migration/provisioning steps remain on failure; reruns never
    /// reissue an active tenant's key. Interruption is observed from before
    /// the first question, so an unanswered concealed question is dropped with
    /// echo restored; later, cancellation settles the owned server.
    ///
    /// # Panics
    /// Panics if the compile-time package version is not valid semver.
    pub async fn run(self) -> Result<ExitCode, WyrdCliError> {
        if self.print_prompt {
            print!("{}", setup_prompt());
            return Ok(ExitCode::SUCCESS);
        }
        let installer = ServerInstaller::official()?;
        let interrupted = interruption();
        tokio::pin!(interrupted);
        // Biased: the signal listeners register before any question is asked.
        let (agent, inputs) = tokio::select! {
            biased;
            signal = &mut interrupted => {
                if self.format == OutputFormat::Text {
                    eprintln!("Local setup stopped before installation, migration, or provisioning; rerun the same command.");
                }
                return signal.map(|()| ExitCode::from(130)).map_err(|source| WyrdCliError::Io { source });
            }
            resolved = async {
                let agent = self.agent().await?;
                Ok::<_, WyrdCliError>((agent, self.resolve(installer.root()).await?))
            } => resolved?,
        };
        let diagnostics = Diagnostics::open(
            installer.root(),
            self.format == OutputFormat::Json || agent.is_some(),
        )?;
        let installed = tokio::select! {
            biased;
            signal = &mut interrupted => {
                diagnostics.notice("Local installation stopped; rerun the same command.");
                return signal.map(|()| ExitCode::from(130)).map_err(|source| WyrdCliError::Io { source });
            }
            installed = async {
                match installer.installed()? {
                    Some(installed) => Ok(installed),
                    None => installer.install().await,
                }
            } => installed?,
        };
        let kms_dir = local_kms_key(installer.root()).map_err(|error| diagnostics.locate(error))?;
        let mut server = DevServer::new(installed, inputs, kms_dir, diagnostics)?;
        let result = tokio::select! {
            biased;
            signal = &mut interrupted => {
                server.diagnostics.notice("Local startup stopped. Committed setup steps remain; rerun the same command. An active tenant's key is never reissued.");
                signal.map(|()| ExitCode::from(130)).map_err(|source| WyrdCliError::Io { source })
            }
            result = server.run(&self.hosts, self.format, agent) => result,
        };
        let settled = server.stop().await;
        let located = |error| server.diagnostics.locate(error);
        match result {
            Ok(code) => settled.map(|()| code).map_err(located),
            Err(error) => {
                settled.map_err(located)?;
                Err(located(error))
            }
        }
    }

    /// The coding agent guided setup starts, chosen before any side effect:
    /// the one `--host`, else the user's choice among installed agents.
    ///
    /// # Errors
    /// Refuses guided setup without an interactive terminal, with more than
    /// one `--host`, with no installed agent, or when the selected agent's
    /// program is not on `PATH`; no agent is substituted.
    async fn agent(&self) -> Result<Option<McpHost>, WyrdCliError> {
        if self.mode != Some(InitMode::Guided) {
            return Ok(None);
        }
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            return Err(dev_error(
                "guided setup",
                "wyrd init guided needs an interactive terminal; nothing has run. Run wyrd init and start the agent with the command it prints",
            ));
        }
        let host = match self.hosts.as_slice() {
            [host] => *host,
            [] => {
                let installed: Vec<McpHost> = McpHost::ALL
                    .into_iter()
                    .filter(|host| host.installed())
                    .collect();
                if installed.is_empty() {
                    return Err(dev_error(
                        "guided setup",
                        "no supported coding agent's program is on PATH; nothing has run. Install one, or run wyrd init and paste the output of wyrd init --print-prompt",
                    ));
                }
                #[cfg(unix)]
                {
                    mcp::prompt_agent(&installed, &mut std::io::stdout())
                        .await
                        .map_err(|source| WyrdCliError::Io { source })?
                }
                #[cfg(not(unix))]
                return Err(dev_error(
                    "guided setup",
                    "name the coding agent with --host; nothing has run",
                ));
            }
            _ => {
                return Err(dev_error(
                    "guided setup",
                    "wyrd init guided starts one coding agent; name at most one --host. Nothing has run",
                ));
            }
        };
        if !host.installed() {
            return Err(dev_error(
                "guided setup",
                "the selected coding agent's program is not on PATH; nothing has run. Install it, or choose another agent with --host",
            ));
        }
        Ok(Some(host))
    }

    /// Resolve every input before any side effect, asking for a missing
    /// database URL (concealed) and tenant only on a usable terminal.
    ///
    /// Unattended runs report all unresolved inputs together. Unset storage
    /// selects absolute defaults beneath the server directory `root`, which
    /// are created; an existing working-directory `.wyrd` is never adopted.
    ///
    /// # Errors
    /// Refuses unsafe local files, invalid or missing inputs, a saved key or
    /// login that belongs to another tenant, a saved key with no saved
    /// `[dev]` tenant, a remote selection without one, and an unreadable
    /// gateway file.
    async fn resolve(&self, root: &Path) -> Result<DevInputs, WyrdCliError> {
        // Check local files before any server operation can issue a key.
        let environment = Environment::Process;
        let key = GlobalConfig::local_api_key(&environment).map_err(map_client_error)?;
        let global = GlobalConfig::load().map_err(|_| dev_error("local config", "config.toml is invalid; correct it or use a separate WYRD_CONFIG_HOME; no server setup has run"))?;
        let (saved_database, saved_platform) =
            GlobalConfig::local_databases(&environment).map_err(map_client_error)?;
        let saved = global.dev;
        let bind = loopback(
            first(
                self.bind.as_deref(),
                "WYRD_SERVER_BIND",
                saved.bind.as_deref(),
            ),
            "127.0.0.1:8080",
            "--bind / WYRD_SERVER_BIND must be a loopback socket address with a nonzero port",
        )?;
        let grpc = loopback(
            first(
                self.grpc_bind.as_deref(),
                "WYRD_GRPC_BIND",
                saved.grpc_bind.as_deref(),
            ),
            "127.0.0.1:50051",
            "--grpc-bind / WYRD_GRPC_BIND must be a loopback socket address with a nonzero port",
        )?;
        let ui = loopback(
            first(None, "WYRD_UI_BIND", None),
            "127.0.0.1:3000",
            "WYRD_UI_BIND must be a loopback socket address with a nonzero port",
        )?;
        if let Some(storage) = &self.storage_url
            && !url::Url::parse(storage).is_ok_and(|url| {
                url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
        {
            return Err(dev_error(
                "input",
                "--storage-url must be a URL without credentials, query, or fragment; supply credential-bearing storage through WYRD_STORAGE_URL and its provider's environment",
            ));
        }
        let gateway = self
            .gateway_file
            .as_deref()
            .map(|path| {
                Ok::<_, WyrdCliError>(match DeploymentFile::read(path)? {
                    DeploymentFile::Apply(apply) => apply,
                    DeploymentFile::One(deployment) => ProviderDeploymentsApply {
                        credentials: Vec::new(),
                        deployments: vec![deployment],
                    },
                    DeploymentFile::Many(deployments) => ProviderDeploymentsApply {
                        credentials: Vec::new(),
                        deployments,
                    },
                })
            })
            .transpose()?;
        let saved_tenant = saved
            .tenant
            .as_deref()
            .map(str::parse::<TenantSlug>)
            .transpose()
            .map_err(|_| dev_error("local config", "config.toml [dev] tenant is invalid; correct it or use a separate WYRD_CONFIG_HOME"))?;
        let interactive = cfg!(unix)
            && !self.non_interactive
            && self.format == OutputFormat::Text
            && std::io::stdin().is_terminal();
        let database = secret_var("WYRD_DATABASE_URL").or(saved_database);
        let tenant = self.tenant.clone().or_else(|| saved_tenant.clone());
        let (database, tenant) = match (database, tenant) {
            (Some(database), Some(tenant)) => (database, tenant),
            #[cfg(unix)]
            (database, tenant) if interactive => {
                let terminal = Terminal::open().map_err(|source| WyrdCliError::Io { source })?;
                let database = match database {
                    Some(database) => database,
                    None => terminal
                        .conceal("PostgreSQL URL for WYRD_DATABASE_URL (input hidden): ")
                        .await
                        .map_err(|source| WyrdCliError::Io { source })?,
                };
                let tenant = match tenant {
                    Some(tenant) => tenant,
                    None => terminal
                        .ask("Tenant slug to provision: ")
                        .await
                        .map_err(|source| WyrdCliError::Io { source })?
                        .trim()
                        .parse()
                        .map_err(|_| dev_error("input", "the tenant slug must be 3-64 lowercase letters, digits, '_' or '-', starting with a letter"))?,
                };
                (database, tenant)
            }
            (None, None) => {
                return Err(dev_error(
                    "input",
                    "unresolved inputs: set WYRD_DATABASE_URL and pass --tenant, or run on a terminal to be asked; nothing has run",
                ));
            }
            (None, Some(_)) => {
                return Err(dev_error(
                    "input",
                    "unresolved input: set WYRD_DATABASE_URL to an externally managed PostgreSQL database, or run on a terminal to be asked; nothing has run",
                ));
            }
            (Some(_), None) => {
                return Err(dev_error(
                    "input",
                    "unresolved input: pass --tenant, or run on a terminal to be asked; nothing has run",
                ));
            }
        };
        if !url::Url::parse(database.expose_secret())
            .is_ok_and(|url| matches!(url.scheme(), "postgres" | "postgresql"))
        {
            return Err(dev_error(
                "input",
                "the database URL must be a postgres:// URL for an externally managed database whose migration login owns its objects",
            ));
        }
        if key.is_some() && saved_tenant.as_ref().is_some_and(|saved| *saved != tenant) {
            return Err(dev_error(
                "saved credential",
                "the saved key belongs to the saved [dev] tenant and is preserved; use a separate WYRD_CONFIG_HOME for another tenant",
            ));
        }
        let endpoint = format!("http://{bind}");
        let origin = canonical_origin(&endpoint).map_err(map_client_error)?;
        if saved_tenant.is_none()
            && global
                .client
                .http_url
                .as_deref()
                .is_some_and(|saved| canonical_origin(saved).ok().as_ref() != Some(&origin))
        {
            return Err(dev_error(
                "saved client",
                "this configuration directory selects another Wyrd server and is preserved; use a separate WYRD_CONFIG_HOME for local setup; nothing has run",
            ));
        }
        if saved_tenant.is_none() && key.is_some() {
            return Err(dev_error(
                "saved credential",
                "the saved key was not created by local setup, so it is preserved; use a separate WYRD_CONFIG_HOME for local setup; nothing has run",
            ));
        }
        validate_saved_login(&endpoint, &tenant, global.client.tenant.as_deref())?;
        let (storage_url, bifrost) = local_data(
            first(
                self.storage_url.as_deref(),
                "WYRD_STORAGE_URL",
                saved.storage_url.as_deref(),
            ),
            first(
                None,
                "WYRD_BIFROST_DATA_DIR",
                saved.bifrost_data_dir.as_deref(),
            ),
            root,
            self.format == OutputFormat::Text,
        )?;
        // The key proves this is the saved deployment (checked against the
        // ready server before any write); a saved endpoint proves setup
        // finished, so a listener override alone is not a first setup.
        let configured = key.is_some() && global.client.http_url.is_some();
        Ok(DevInputs {
            offer_gateway: interactive && !self.skip_gateway && !configured,
            configured,
            database,
            platform_database: secret_var("WYRD_PLATFORM_DATABASE_URL").or(saved_platform),
            tenant,
            bind,
            grpc,
            ui,
            storage_url,
            bifrost,
            gateway,
            interactive,
        })
    }
}

/// Refuse an unrelated saved login for `endpoint` before setup.
///
/// # Errors
/// Returns saved-login validation errors and a refusal naming the
/// `WYRD_CONFIG_HOME` separation when a login selects another tenant.
fn validate_saved_login(
    endpoint: &str,
    tenant: &TenantSlug,
    selector: Option<&str>,
) -> Result<(), WyrdCliError> {
    if let Some(dir) = Environment::Process.config_dir() {
        let origin = canonical_origin(endpoint).map_err(map_client_error)?;
        if SavedLogins::at(dir)
            .select(&origin, selector)
            .map_err(map_client_error)?
            .is_some_and(|login| login.tenant_key != *tenant)
        {
            return Err(dev_error(
                "saved login",
                "an unrelated login for this endpoint is preserved; use a separate WYRD_CONFIG_HOME for local setup",
            ));
        }
    }
    Ok(())
}

/// The first supplied value: `argument`, then environment `variable`, then
/// the `saved` setting.
fn first(argument: Option<&str>, variable: &str, saved: Option<&str>) -> Option<String> {
    argument
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(variable)
                .ok()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| saved.map(str::to_owned))
}

/// Read a secret-bearing environment variable; empty means unset.
fn secret_var(variable: &str) -> Option<SecretString> {
    std::env::var(variable)
        .ok()
        .filter(|value| !value.is_empty())
        .map(SecretString::from)
}

/// Select the storage URL and absolute Bifrost root, defaulting each to a
/// created directory beneath the server directory `root`.
///
/// A defaulted storage selection is explained once in text mode (`announce`),
/// with its absolute location; an existing working-directory `.wyrd` is
/// named but not adopted. JSON mode reports the location in its result.
///
/// # Errors
/// Refuses an unresolvable Bifrost path and default directories that cannot
/// be created.
fn local_data(
    storage: Option<String>,
    bifrost: Option<String>,
    root: &Path,
    announce: bool,
) -> Result<(String, PathBuf), WyrdCliError> {
    let created = |path: PathBuf| {
        std::fs::create_dir_all(&path).map(|()| path).map_err(|_| {
            dev_error(
                "local persistence",
                "the local data directory could not be created; restore safe permissions on the Wyrd config directory or set WYRD_STORAGE_URL and WYRD_BIFROST_DATA_DIR",
            )
        })
    };
    let bifrost = match bifrost {
        Some(path) => std::path::absolute(path).map_err(|_| {
            dev_error(
                "input",
                "WYRD_BIFROST_DATA_DIR must name a resolvable directory",
            )
        })?,
        None => created(root.join("data").join("bifrost"))?,
    };
    if let Some(storage) = storage {
        return Ok((storage, bifrost));
    }
    let path = created(root.join("data").join("storage"))?;
    if announce {
        println!(
            "WYRD_STORAGE_URL is unset; using local storage at {} (saved as [dev] storage_url).",
            path.display()
        );
    }
    if announce && Path::new(".wyrd").is_dir() {
        println!(
            "The existing ./.wyrd directory is not adopted; pass --storage-url and set WYRD_BIFROST_DATA_DIR to use it."
        );
    }
    let storage = url::Url::from_file_path(&path)
        .map_err(|()| dev_error("input", "the local storage path is not absolute"))?;
    Ok((storage.to_string(), bifrost))
}

impl DevServer {
    /// Retain a compatible installed release, its loopback listener settings,
    /// and the local `[kms]` key directory every server child receives.
    ///
    /// # Errors
    /// Refuses a release outside the CLI's supported version line.
    ///
    /// # Panics
    /// Panics if the compile-time package version is not valid semver.
    fn new(
        installed: InstalledServer,
        inputs: DevInputs,
        kms_dir: PathBuf,
        diagnostics: Diagnostics,
    ) -> Result<Self, WyrdCliError> {
        let cli = semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("the CLI package version is semver");
        if !compatible(&cli, &installed.version) {
            return Err(WyrdCliError::ServerVersionIncompatible {
                cli,
                server: installed.version,
            });
        }
        Ok(Self {
            installed,
            endpoint: format!("http://{}", inputs.bind),
            inputs,
            kms_dir,
            child: None,
            ui: None,
            agent: None,
            diagnostics,
        })
    }

    /// Construct each child with the same resolved inputs as canonical
    /// server environment variables, never arguments, preserving production
    /// hardening. The selected listeners override any server-file setting,
    /// and the retained local key is the server's ordinary file-backed
    /// `[kms]`, replacing every caller-supplied `WYRD_KMS_*` setting.
    fn command(&self) -> Command {
        let inputs = &self.inputs;
        let mut command = Command::new(self.installed.binary());
        command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .env("WYRD_DATABASE_URL", inputs.database.expose_secret())
            .env("WYRD_SERVER_BIND", inputs.bind.to_string())
            .env("WYRD_GRPC_BIND", inputs.grpc.to_string())
            .env("WYRD_PUBLIC_URL", format!("http://{}", inputs.ui))
            .env("WYRD_STORAGE_URL", &inputs.storage_url)
            .env("WYRD_BIFROST_DATA_DIR", &inputs.bifrost);
        if let Some(platform) = &inputs.platform_database {
            command.env("WYRD_PLATFORM_DATABASE_URL", platform.expose_secret());
        }
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("WYRD_KMS_") {
                command.env_remove(name);
            }
        }
        command
            .env("WYRD_KMS_BACKEND", "file")
            .env("WYRD_KMS_ACTIVE_KEY", LOCAL_KMS_KEY)
            .env("WYRD_KMS_KEY_DIR", &self.kms_dir);
        command
    }

    /// Construct the UI child: the installed adapter-node build on the system
    /// Node, listening on the UI bind with that address as its trusted public
    /// origin, so forwarded headers are never consulted, and calling the
    /// server at its loopback endpoint.
    fn ui_command(&self) -> Command {
        let ui = self.inputs.ui;
        let mut command = Command::new("node");
        command
            .arg(self.installed.dir.join(UI_ENTRY))
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .env("HOST", ui.ip().to_string())
            .env("PORT", ui.port().to_string())
            .env("ORIGIN", format!("http://{ui}"))
            .env("WYRD_SERVER_URL", &self.endpoint);
        command
    }

    /// Refuse an installed release without the production UI, or an absent,
    /// failing, or pre-[`NODE_MAJOR`] system `node`, before any server step.
    ///
    /// # Errors
    /// Returns the `ui` stage with install or Node.js guidance.
    async fn check_ui(&self) -> Result<(), WyrdCliError> {
        if !self.installed.dir.join(UI_ENTRY).is_file() {
            return Err(dev_error(
                "ui",
                "the installed release has no production UI; run `wyrd server install` and rerun; no server step has run",
            ));
        }
        let version = Command::new("node")
            .arg("--version")
            .output()
            .await
            .map_err(|_| dev_error("ui", NODE_REQUIRED))?;
        let major = String::from_utf8_lossy(&version.stdout)
            .trim()
            .strip_prefix('v')
            .and_then(|version| version.split('.').next()?.parse::<u32>().ok());
        if !version.status.success() || major.is_none_or(|major| major < NODE_MAJOR) {
            return Err(dev_error("ui", NODE_REQUIRED));
        }
        Ok(())
    }

    /// Migrate, serve, save settings, provision, persist, authenticate a new
    /// client, apply any requested gateway document, and wait.
    ///
    /// The exact saved key must first authenticate against the selected ready
    /// server, proving it serves the saved deployment, before any saved
    /// setting is replaced or a tenant is created; no saved login or ambient
    /// credential can stand in for it, and the proof writes no file. Settings are then saved before
    /// provisioning so a protected-file failure surfaces before a one-time
    /// key is issued. Only first setup offers the
    /// gateway and detected hosts; `configured` restarts skip both offers
    /// unless a gateway file or hosts were selected explicitly. Both children
    /// stay observed during every offer: either exit cancels any unanswered
    /// question.
    ///
    /// # Errors
    /// Returns a stage-specific recovery message without child secret output.
    /// Committed server operations survive a failed later stage. The children
    /// remain owned by this handle and are settled by `stop` on every exit.
    ///
    /// # Panics
    /// Panics if either child is not retained after readiness.
    async fn run(
        &mut self,
        hosts: &[McpHost],
        format: OutputFormat,
        agent: Option<McpHost>,
    ) -> Result<ExitCode, WyrdCliError> {
        self.start().await?;
        let grpc = format!("http://{}", self.inputs.grpc);
        if let Some(key) =
            GlobalConfig::local_api_key(&Environment::Process).map_err(map_client_error)?
        {
            proven(saved_key_config(&self.endpoint, &grpc, key)).await.map_err(|_| {
                dev_error(
                    "saved credential",
                    "the selected server does not accept the saved key, so saved settings are kept and no tenant was created; for another database use a separate WYRD_CONFIG_HOME, or restore the key or use wyrd platform tenant recover-admin",
                )
            })?;
        }
        self.save_settings()?;
        let tenant = self.provision(&self.inputs.tenant).await?;
        self.save_tenant(&tenant).await?;
        drop(tenant);
        let client = saved_client(&self.endpoint, &grpc).await?;
        let Self {
            child,
            ui,
            agent: started,
            endpoint,
            inputs,
            diagnostics,
            ..
        } = self;
        let child = child
            .as_mut()
            .expect("the server is retained after readiness");
        let ui = ui.as_mut().expect("the UI is retained after readiness");
        let gateway = tokio::select! {
            configured = inputs.configure_gateway(client, diagnostics) => configured?,
            exited = Self::exited(child, ui) => return exited,
        };
        // Guided setup connects exactly its agent.
        let hosts = agent.as_ref().map_or(hosts, std::slice::from_ref);
        let offer = !inputs.configured || !hosts.is_empty();
        let mcp = if offer {
            tokio::select! {
                offered = mcp::offer_local(hosts, endpoint, inputs.interactive) => offered?,
                exited = Self::exited(child, ui) => return exited,
            }
        } else {
            None
        };
        if format == OutputFormat::Text {
            match &mcp {
                Some(report) => {
                    report.print_text();
                    if agent.is_none() {
                        report.print_handoff(&setup_prompt());
                    }
                }
                None if offer => {
                    println!("MCP setup skipped; connect a host later with wyrd mcp install.");
                }
                None => {}
            }
        }
        let mcp = mcp.map(McpInstallReport::into_result).transpose()?;
        let ready = DevReady {
            ready: true,
            endpoint: endpoint.clone(),
            grpc: format!("http://{}", inputs.grpc),
            ui: format!("http://{}", inputs.ui),
            tenant: inputs.tenant.to_string(),
            storage_url: redacted(&inputs.storage_url),
            bifrost_data_dir: inputs.bifrost.clone(),
            config_dir: Environment::Process.config_dir(),
            gateway,
            mcp,
            log: diagnostics.path().map(Path::to_path_buf),
            setup_prompt: setup_prompt(),
        };
        match format {
            OutputFormat::Text => ready.print_text(),
            // One line, so a caller reads readiness while the server serves.
            OutputFormat::Json => println!(
                "{}",
                serde_json::to_string(&ready).map_err(|error| WyrdCliError::Output {
                    detail: error.to_string(),
                })?
            ),
        }
        drop(ready);
        if let Some(host) = agent {
            Self::guide(host, started, child, ui).await?;
        }
        Self::exited(child, ui).await
    }

    /// Start `host` on the setup prompt with the terminal and report how it
    /// ended, while the server and UI stay observed. The agent's exit alone
    /// never claims setup succeeded; the server keeps serving afterwards.
    ///
    /// # Errors
    /// Returns the server-exit failure of [`DevServer::exited`] when the
    /// server or UI exits first; `stop` then settles the agent before them.
    async fn guide(
        host: McpHost,
        started: &mut Option<Agent>,
        server: &mut Child,
        ui: &mut Child,
    ) -> Result<(), WyrdCliError> {
        let label = host.label();
        println!(
            "Starting {label} on the setup prompt in this directory. Wyrd keeps serving after it exits."
        );
        #[cfg(unix)]
        let terminal = SavedTerminal::save().map_err(|source| WyrdCliError::Io { source })?;
        let child = match host.command(&setup_prompt()).kill_on_drop(true).spawn() {
            Ok(child) => child,
            Err(error) => {
                eprintln!(
                    "{label} could not be started ({}). Wyrd keeps serving; start the agent yourself with wyrd init's printed command, or press Ctrl-C to stop.",
                    error.kind()
                );
                return Ok(());
            }
        };
        let agent = started.insert(Agent {
            child,
            #[cfg(unix)]
            terminal,
        });
        let status = tokio::select! {
            status = agent.child.wait() => status,
            exited = Self::exited(server, ui) => return exited.map(drop),
        };
        agent.restore();
        let ended = match status {
            Ok(status) if status.success() => "exited".to_owned(),
            Ok(status) => format!("exited unsuccessfully ({status})"),
            Err(error) => format!("could not be observed ({})", error.kind()),
        };
        println!(
            "{label} {ended}. Setup is confirmed only by the stored verification evidence the prompt asks the agent to check. Wyrd keeps serving; press Ctrl-C to stop."
        );
        Ok(())
    }

    /// Save the resolved settings and database URLs through the protected
    /// configuration owner once migration has proven the database.
    ///
    /// # Errors
    /// Refuses unsafe or unwritable configuration before any key is issued.
    fn save_settings(&self) -> Result<(), WyrdCliError> {
        let inputs = &self.inputs;
        GlobalConfig::save_local_dev(
            &Environment::Process,
            &DevSection {
                tenant: Some(inputs.tenant.to_string()),
                bind: Some(inputs.bind.to_string()),
                grpc_bind: Some(inputs.grpc.to_string()),
                storage_url: Some(inputs.storage_url.clone()),
                bifrost_data_dir: Some(inputs.bifrost.display().to_string()),
            },
            &inputs.database,
            inputs.platform_database.as_ref(),
        )
        .map_err(|_| dev_error("local persistence", "local settings could not be saved; restore safe permissions on the Wyrd config directory and rerun. No tenant key has been issued"))
    }

    /// Commit the issued, saved, or recovered key before its endpoints
    /// through the existing file owners.
    ///
    /// An active tenant whose one-time key was never saved needs platform
    /// recovery: only an interactive run holding `WYRD_PLATFORM_CREDENTIAL`
    /// that confirms rotation calls the existing platform recovery. Every
    /// other run fails with that guidance; nothing is reissued implicitly.
    ///
    /// # Errors
    /// Refuses conflicting keys, unsafe persistence, and a lost key without
    /// confirmed authority; committed setup remains.
    async fn save_tenant(&self, tenant: &ProvisionedTenant) -> Result<(), WyrdCliError> {
        let saved = match (
            GlobalConfig::local_api_key(&Environment::Process).map_err(map_client_error)?,
            &tenant.key,
        ) {
            (None, None) => Some(self.recover(tenant).await?),
            (saved, _) => saved,
        };
        let candidate = tenant.credential(saved.as_ref())?;
        self.diagnostics.progress(&format!(
            "Tenant {} ({}) is active; saving local client configuration.",
            self.inputs.tenant, tenant.id
        ));
        GlobalConfig::save_local(
            &Environment::Process,
            &self.endpoint,
            &format!("http://{}", self.inputs.grpc),
            candidate,
        )
        .map_err(|_| dev_error("local persistence", "the tenant may already be active; restore safe local file permissions and rerun. If its one-time key was not saved, use explicit platform tenant recover-admin; rerunning never replaces it"))
    }

    /// Rotate a lost tenant-admin key through the existing platform recovery
    /// after explicit terminal confirmation with `WYRD_PLATFORM_CREDENTIAL`.
    ///
    /// # Errors
    /// Refuses without a terminal, platform credential, or confirmation, and
    /// returns the platform's refusal.
    async fn recover(&self, tenant: &ProvisionedTenant) -> Result<SecretString, WyrdCliError> {
        #[cfg(unix)]
        if self.inputs.interactive && secret_var("WYRD_PLATFORM_CREDENTIAL").is_some() {
            let answer = Terminal::open()
                .map_err(|source| WyrdCliError::Io { source })?
                .ask(&format!(
                    "Tenant {} is active but its one-time key was not saved. Rotate its administrative key with WYRD_PLATFORM_CREDENTIAL? [y/N]: ",
                    self.inputs.tenant
                ))
                .await
                .map_err(|source| WyrdCliError::Io { source })?;
            if answer.trim().eq_ignore_ascii_case("y") {
                let server = url::Url::parse(&self.endpoint)
                    .map_err(|_| dev_error("recovery", "the local endpoint is not a URL"))?;
                let recovered = PlatformEndpoint { server }
                    .connect()
                    .await?
                    .recover_tenant_admin(tenant.id)
                    .await
                    .map_err(|source| WyrdCliError::Server { source })?;
                return Ok(SecretString::from(recovered.credential.expose().to_owned()));
            }
        }
        Err(dev_error(
            "saved credential",
            "the tenant is active but its one-time key was not saved and nothing was reissued; rerun on a terminal with WYRD_PLATFORM_CREDENTIAL set and confirm rotation, or use wyrd platform tenant recover-admin",
        ))
    }

    /// Check the UI prerequisites, reserve both HTTP listeners through
    /// migration, then start and await the ordinary server and, once it is
    /// ready, the UI.
    ///
    /// # Errors
    /// Refuses a missing UI or Node.js, occupied listeners, migration, or
    /// readiness. Cancellation leaves committed migrations intact and the
    /// children owned here.
    async fn start(&mut self) -> Result<(), WyrdCliError> {
        self.check_ui().await?;
        let reservation = std::net::TcpListener::bind(self.inputs.bind)
            .map_err(|_| dev_error("listener", "WYRD_SERVER_BIND is occupied or unavailable; stop the other listener or choose another loopback port"))?;
        let ui_reservation = std::net::TcpListener::bind(self.inputs.ui)
            .map_err(|_| dev_error("listener", "WYRD_UI_BIND is occupied or unavailable; stop the other listener or choose another loopback port"))?;
        self.migrate().await?;
        drop(reservation);
        let mut command = self.command();
        self.diagnostics.attach(&mut command)?;
        let child = self.child.insert(command.spawn().map_err(|_| {
            dev_error(
                "startup",
                "check the installed server and listener availability, then rerun",
            )
        })?);
        self.diagnostics.relay(child);
        Self::ready(child, &format!("{}/readyz", self.endpoint)).await?;
        drop(ui_reservation);
        let mut command = self.ui_command();
        self.diagnostics.attach(&mut command)?;
        let ui =
            self.ui.insert(command.spawn().map_err(|_| {
                dev_error("startup", "check the installed UI and Node.js, then rerun")
            })?);
        self.diagnostics.relay(ui);
        Self::ready(ui, &format!("http://{}/", self.inputs.ui)).await
    }

    /// Invoke the installed server's durable migration owner without its output.
    ///
    /// # Errors
    /// Returns secret-free guidance on failure; committed migrations remain.
    async fn migrate(&self) -> Result<(), WyrdCliError> {
        self.diagnostics.progress(&format!(
            "Migrating the installed Wyrd server {}.",
            self.installed.version
        ));
        let migrated = self.command().arg("migrate").output().await.map_err(|_| {
            dev_error(
                "migration",
                "check the installed binary and database connectivity, then rerun",
            )
        })?;
        if !migrated.status.success() {
            return Err(dev_error(
                "migration",
                "check database connectivity and that the ordinary migration login owns the database objects; migrations may have committed and are safe to rerun",
            ));
        }
        Ok(())
    }

    /// Provision through server setup and retain only the returned tenant data.
    ///
    /// # Errors
    /// Refuses failed setup or an unrecognizable response. Committed setup may
    /// remain; cancellation never reissues or rolls it back.
    async fn provision(&self, tenant: &TenantSlug) -> Result<ProvisionedTenant, WyrdCliError> {
        let failed = || {
            dev_error(
                "setup",
                "rerun with the same tenant; committed setup remains in the database",
            )
        };
        let password = generated_admin_password();
        let mut child = self
            .command()
            .args([
                "setup",
                "--tenant",
                tenant.as_str(),
                "--server",
                &self.endpoint,
                "--admin-username",
                LOCAL_ADMIN_USERNAME,
                "--admin-password-stdin",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| failed())?;
        if let Some(mut stdin) = child.stdin.take() {
            let line = Zeroizing::new(format!("{}\n", password.expose_secret()));
            // Setup for an already-active tenant exits without reading stdin,
            // so a closed pipe is not a failure; the exit status decides.
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, line.as_bytes()).await;
        }
        let setup = child.wait_with_output().await.map_err(|_| failed())?;
        let setup_succeeded = setup.status.success();
        let printed = SecretString::from(String::from_utf8(setup.stdout)
            .map_err(|_| dev_error("setup response", "the installed server returned invalid output; check its compatible release before rerunning"))?);
        disclose_root(printed.expose_secret(), &self.diagnostics);
        if setup_succeeded
            && printed
                .expose_secret()
                .lines()
                .any(|line| line == format!("admin_username: {LOCAL_ADMIN_USERNAME}"))
        {
            self.disclose_admin(tenant, &password);
        }
        if !setup_succeeded {
            return Err(dev_error(
                "setup",
                "the platform root or tenant may already exist; rerun with WYRD_PLATFORM_CREDENTIAL if the root exists and the tenant does not; recover-root restores lost platform access",
            ));
        }
        ProvisionedTenant::parse(printed.expose_secret())
    }

    /// Disclose the first-use administrator's generated initial password,
    /// once, only to the invoking terminal, with the UI page it signs in at.
    /// Without a terminal the password is never shown; the notice names the
    /// offline CLI reset that the saved tenant administrator credential allows.
    fn disclose_admin(&self, tenant: &TenantSlug, password: &SecretString) {
        let login = format!("http://{}/t/{}/login", self.inputs.ui, tenant.as_str());
        if to_terminal(&format!(
            "Tenant administrator (shown once; store securely):\n  username: {LOCAL_ADMIN_USERNAME}\n  password: {}\n  sign in: {login}",
            password.expose_secret()
        ))
        .is_err()
        {
            self.diagnostics.notice(&format!(
                "Tenant administrator `{LOCAL_ADMIN_USERNAME}` was created, but no invoking terminal received its initial password; with the saved administrator credential and `--server` / `WYRD_SERVER_URL`, run `wyrd principal list --kind user` to find `{LOCAL_ADMIN_USERNAME}`'s id, then `wyrd principal user password-reset <principal-id>` and enter the one-time code at the returned reset URL."
            ));
        }
    }

    /// Observe the owned server and UI; every unsolicited exit of either is a
    /// failure. Reaped statuses stay cached on the children, so `stop` still
    /// settles both.
    ///
    /// # Errors
    /// Returns redacted recovery guidance if waiting fails or a child exits.
    async fn exited(server: &mut Child, ui: &mut Child) -> Result<ExitCode, WyrdCliError> {
        tokio::select! {
            waited = server.wait() => waited,
            waited = ui.wait() => waited,
        }
        .map_err(|_| {
            dev_error(
                "server exit",
                "rerun; saved client configuration and committed server state remain",
            )
        })?;
        Err(dev_error(
            "server exit",
            "the foreground server or UI exited; rerun with the same tenant and configuration directory",
        ))
    }

    /// Wait for `child` to answer a successful `GET url`, refusing an occupied
    /// listener: a child that exits first fails readiness.
    ///
    /// # Errors
    /// Returns a redacted readiness failure if the child exits or is not ready
    /// within the existing two-minute local-server readiness budget.
    async fn ready(child: &mut Child, url: &str) -> Result<(), WyrdCliError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| dev_error("readiness", "check local HTTP connectivity and rerun"))?;
        tokio::time::timeout(Duration::from_mins(2), async {
            loop {
                if child.try_wait()
                    .map_err(|_| dev_error("readiness", "the server or UI could not be observed; rerun"))?.is_some() {
                    return Err(dev_error("readiness", "the server or UI exited before readiness; inspect its redacted diagnostics and rerun"));
                }
                if http.get(url).send().await
                    .is_ok_and(|response| response.status().is_success()) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.map_err(|_| dev_error("readiness", "the server or UI did not become ready within two minutes; inspect its diagnostics and rerun"))?
    }

    /// Settle the UI and the server together before returning to the caller.
    ///
    /// # Errors
    /// Returns the first shutdown failure; both children are still settled.
    async fn stop(&mut self) -> Result<(), WyrdCliError> {
        let agent = match self.agent.take() {
            Some(agent) => {
                let settled = settle(Some(agent.child)).await;
                // `settle` consumed the child; its saved terminal remains.
                #[cfg(unix)]
                agent.terminal.restore();
                settled
            }
            None => Ok(()),
        };
        let (ui, server) = tokio::join!(settle(self.ui.take()), settle(self.child.take()));
        agent.and(ui).and(server)
    }
}

/// Forward termination to an owned child and reap it.
///
/// # Errors
/// Returns a shutdown failure if signalling or reaping fails. A child
/// exceeding the server's 35-second drain budget plus ten-second grace is
/// killed and reaped; it cannot remain detached from the CLI.
async fn settle(child: Option<Child>) -> Result<(), WyrdCliError> {
    let Some(mut child) = child else {
        return Ok(());
    };
    if let Some(pid) = child.id() {
        let signalled = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .await
            .map_err(|_| {
                dev_error(
                    "shutdown",
                    "the server or UI could not be signalled; stop it before rerunning",
                )
            })?;
        if !signalled.success()
            && child
                .try_wait()
                .map_err(|_| dev_error("shutdown", "the server or UI could not be observed"))?
                .is_none()
        {
            child.kill().await.map_err(|_| {
                dev_error(
                    "shutdown",
                    "stop the remaining server or UI before rerunning",
                )
            })?;
        }
    }
    if let Ok(result) = tokio::time::timeout(Duration::from_secs(45), child.wait()).await {
        result.map_err(|_| {
            dev_error(
                "shutdown",
                "the server or UI could not be reaped; stop it before rerunning",
            )
        })?;
    } else {
        child.kill().await.map_err(|_| {
            dev_error(
                "shutdown",
                "stop the remaining server or UI before rerunning",
            )
        })?;
        return Err(dev_error(
            "shutdown",
            "the server or UI exceeded its drain deadline and was killed; rerun with the same configuration",
        ));
    }
    Ok(())
}

/// Server-derived tenant identity and its optional one-time credential.
struct ProvisionedTenant {
    /// Exact identity used to reject another tenant's saved key.
    id: DataTenantId,
    /// Newly issued key; absent when the tenant was already active.
    key: Option<SecretString>,
}

impl ProvisionedTenant {
    /// Parse the installed server's existing first-use or active-tenant output.
    ///
    /// # Errors
    /// Refuses responses without a recognizable typed tenant identity.
    fn parse(printed: &str) -> Result<Self, WyrdCliError> {
        let key = printed
            .lines()
            .find_map(|line| line.strip_prefix("admin_credential: "))
            .map(|key| SecretString::from(key.to_owned()));
        let tenant_id: DataTenantId = printed.lines().find_map(|line| {
            line.strip_prefix("tenant_id: ").or_else(|| line.strip_prefix("Tenant `")
                .and_then(|line| line.split_once(" (").and_then(|(_, tail)| tail.split_once(')').map(|(id, _)| id))))
        }).and_then(|id| id.parse().ok()).ok_or_else(|| dev_error("setup response", "the installed server returned no recognizable tenant identity; check its compatible release before rerunning"))?;
        Ok(Self { id: tenant_id, key })
    }

    /// Select the issued or saved key and verify it names this tenant.
    ///
    /// # Errors
    /// Refuses another tenant's default key without changing it.
    fn credential<'a>(
        &'a self,
        saved: Option<&'a SecretString>,
    ) -> Result<Option<&'a SecretString>, WyrdCliError> {
        let candidate = self.key.as_ref().or(saved);
        if let Some(candidate) = candidate
            && !candidate
                .expose_secret()
                .starts_with(&format!("wyrd_sk_{}_", self.id.as_uuid().simple()))
        {
            return Err(dev_error(
                "saved credential",
                "the existing default key belongs to another tenant and is preserved; use a separate WYRD_CONFIG_HOME or restore the requested tenant's key",
            ));
        }
        Ok(candidate)
    }
}

/// Username of the human administrator first use creates for the tenant.
const LOCAL_ADMIN_USERNAME: &str = "admin";

/// A fresh random initial password for the first-use administrator: 24
/// alphanumeric characters (about 143 bits), inside the server's password
/// policy and never in its common-password list.
fn generated_admin_password() -> SecretString {
    use rand::distr::{Alphanumeric, SampleString as _};
    SecretString::from(Alphanumeric.sample_string(&mut rand::rng(), 24))
}

/// Write a one-time secret disclosure to the invoking terminal only: stderr
/// when it is a terminal, else the process's controlling terminal. A
/// redirected stream never receives it.
///
/// # Errors
/// Returns an IO error when no terminal is attached or the write fails.
fn to_terminal(text: &str) -> std::io::Result<()> {
    let stderr = std::io::stderr();
    if stderr.is_terminal() {
        let mut stderr = stderr.lock();
        writeln!(stderr, "{text}")?;
        return stderr.flush();
    }
    let mut terminal = std::fs::OpenOptions::new().write(true).open("/dev/tty")?;
    writeln!(terminal, "{text}")?;
    terminal.flush()
}

/// Disclose a newly initialized root only to the invoking terminal.
/// An unavailable terminal reports recovery guidance as a notice; tenant
/// persistence continues.
fn disclose_root(printed: &str, diagnostics: &Diagnostics) {
    if let Some(root) = printed
        .lines()
        .find(|line| line.starts_with("wyrd_global_"))
        && to_terminal(&format!(
            "Platform administrative credential (store securely):\n{root}"
        ))
        .is_err()
    {
        diagnostics.notice(
            "Platform root initialized, but no invoking terminal received its credential; use wyrd-server recover-root when platform administration is needed.",
        );
    }
}

/// Directory under the install root holding the local `[kms]` key.
const LOCAL_KMS_DIR: &str = "kms";

/// Name of the one local `[kms]` key file, and its key reference.
const LOCAL_KMS_KEY: &str = "local";

/// Ensure the local deployment has the `[kms]` key its server wraps every
/// stored secret under before the first boot, and return the key directory
/// to supply as `WYRD_KMS_KEY_DIR`.
///
/// The key is 32 random bytes retained in an owner-only `kms/local` under the
/// install root, and every later run reuses it, so stored secrets keep
/// opening across restarts, working directories, and releases. The file is
/// staged beside its destination and moved into place without replacing an
/// existing key, so an interrupted or concurrent first run never leaves a
/// partial key or overwrites the one existing secrets are wrapped under. The
/// key is never printed.
///
/// # Errors
/// Returns a secret-free local-persistence error when the directory or key
/// cannot be created or moved into place.
fn local_kms_key(root: &Path) -> Result<PathBuf, WyrdCliError> {
    let failed = || {
        dev_error(
            "local persistence",
            "the local stored-secret key could not be written; restore safe permissions on the Wyrd config directory and rerun",
        )
    };
    let dir = root.join(LOCAL_KMS_DIR);
    let path = dir.join(LOCAL_KMS_KEY);
    if path.is_file() {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir).map_err(|_| failed())?;
    let key = SecretBox::new(Box::new(rand::random::<[u8; 32]>()));
    // `NamedTempFile` is created owner-only, the mode the server requires of
    // a `[kms]` key file.
    let mut staged = tempfile::NamedTempFile::new_in(&dir).map_err(|_| failed())?;
    staged
        .write_all(Zeroizing::new(BASE64_STANDARD.encode(key.expose_secret())).as_bytes())
        .and_then(|()| staged.as_file().sync_all())
        .map_err(|_| failed())?;
    match staged.persist_noclobber(&path) {
        Ok(_) => Ok(dir),
        // A concurrent first run retained its key first; reuse it.
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(dir),
        Err(_) => Err(failed()),
    }
}

/// Select one listener from the resolved `value`, else the ordinary
/// loopback `default`.
///
/// # Errors
/// Returns `refusal` for an unparsable, non-loopback, or zero-port address.
fn loopback(
    value: Option<String>,
    default: &str,
    refusal: &'static str,
) -> Result<SocketAddr, WyrdCliError> {
    value
        .as_deref()
        .unwrap_or(default)
        .parse::<SocketAddr>()
        .ok()
        .filter(|bind| bind.ip().is_loopback() && bind.port() != 0)
        .ok_or_else(|| dev_error("input", refusal))
}

/// Builds a deployment's authentication naming its credential.
type ProviderAuth = fn(&str) -> serde_json::Value;

/// Known provider keys the gateway offer detects: provider (also its
/// adapter and default deployment name), variables in precedence order, and
/// the deployment authentication naming its credential.
const PROVIDERS: [(&str, &[&str], ProviderAuth); 4] = [
    (
        "openai",
        &["OPENAI_API_KEY"],
        |credential| serde_json::json!({"bearer": {"credential": credential}}),
    ),
    (
        "anthropic",
        &["ANTHROPIC_API_KEY"],
        |credential| serde_json::json!({"api_key_header": {"header": "x-api-key", "credential": credential}}),
    ),
    (
        "gemini",
        &["GOOGLE_API_KEY", "GEMINI_API_KEY"],
        |credential| serde_json::json!({"api_key_header": {"header": "x-goog-api-key", "credential": credential}}),
    ),
    (
        "jev",
        &["TYPESAFE_API_KEY"],
        |credential| serde_json::json!({"bearer": {"credential": credential}}),
    ),
];

impl DevInputs {
    /// Apply the explicitly requested gateway document, or on a fresh
    /// interactive setup the approved offer, through the same atomic owner as
    /// `wyrd gateway deployment put`, then confirm every applied deployment
    /// reads back through the redacted administration surface. Without a
    /// document to apply, it reads the tenant's stored deployments instead.
    ///
    /// Returns the gateway summary; a failed read of stored deployments is
    /// [`GatewaySummary::Unknown`], never absence. No provider is called; key
    /// validity is not claimed.
    ///
    /// # Errors
    /// Returns terminal failures, an invalid offered document, the apply
    /// error, and a failed read-back. A refusal applies nothing, but an error
    /// can also follow a commit whose response was lost, so the failure is
    /// reported as uncertain; reapplying the same named document is safe.
    async fn configure_gateway(
        &self,
        client: WyrdClient,
        diagnostics: &Diagnostics,
    ) -> Result<GatewaySummary, WyrdCliError> {
        let offered = match &self.gateway {
            None if self.offer_gateway => offer_gateway().await?,
            _ => None,
        };
        let Some(apply) = self.gateway.as_ref().or(offered.as_ref()) else {
            return Ok(GatewaySummary::read(stored_deployments(&client).await));
        };
        let gateway = Gateway::connect_with(&client).await?;
        let names: Vec<String> = apply
            .deployments
            .iter()
            .map(|deployment| deployment.name.to_string())
            .collect();
        if let Err(source) = apply_deployments_with(client, apply).await {
            diagnostics.notice(
                "Gateway setup did not complete; tenant setup remains. A refused document applies nothing, but if the response was lost the gateway changes may have committed. Inspect them with wyrd gateway deployment list once the server is running, then rerun: reapplying the same named document is safe. Or pass --skip-gateway.",
            );
            return Err(WyrdCliError::Server { source });
        }
        let committed = gateway.deployments().await?;
        if !names.iter().all(|name| {
            committed
                .iter()
                .any(|deployment| deployment.name.as_str() == name)
        }) {
            return Err(dev_error(
                "gateway",
                "the applied deployments could not be read back; inspect wyrd gateway deployment list and rerun",
            ));
        }
        Ok(GatewaySummary::Applied(names))
    }
}

/// The names of the tenant's stored gateway deployments.
///
/// # Errors
/// Returns the connection or read failure.
async fn stored_deployments(
    client: &WyrdClient,
) -> Result<Vec<String>, wyrd_spec::error::WyrdError> {
    let deployments = Gateway::connect_with(client).await?.deployments().await?;
    Ok(deployments
        .into_iter()
        .map(|deployment| deployment.name.to_string())
        .collect())
}

/// Offer detected provider keys on the terminal and build the approved
/// composite document with `local_env` credentials, resolved exactly as a
/// `--gateway-file` document. Only names are shown, never values.
///
/// Returns `None` when no key is detected or the offer is declined.
///
/// # Errors
/// Returns terminal failures and an invalid resulting document.
#[cfg(unix)]
async fn offer_gateway() -> Result<Option<ProviderDeploymentsApply>, WyrdCliError> {
    let io = |source| WyrdCliError::Io { source };
    let detected: Vec<(&str, &str, ProviderAuth)> = PROVIDERS
        .iter()
        .filter_map(|(provider, variables, auth)| {
            variables
                .iter()
                .find(|variable| secret_var(variable).is_some())
                .map(|variable| (*provider, *variable, *auth))
        })
        .collect();
    if detected.is_empty() {
        println!(
            "No provider key variables (OPENAI_API_KEY, ANTHROPIC_API_KEY, GOOGLE_API_KEY or GEMINI_API_KEY, TYPESAFE_API_KEY) are set; gateway setup skipped."
        );
        return Ok(None);
    }
    let terminal = Terminal::open().map_err(io)?;
    println!("Detected provider keys:");
    for (index, (provider, variable, _)) in detected.iter().enumerate() {
        println!(
            "  {}) {provider} from {variable} as deployment {provider}",
            index + 1
        );
    }
    let chosen = loop {
        let answer = terminal
            .ask("Configure which providers in the gateway? [numbers, all, or empty for none]: ")
            .await
            .map_err(io)?;
        if let Some(chosen) = mcp::selected(&detected, &answer) {
            break chosen;
        }
        println!("Enter numbers between 1 and {}.", detected.len());
    };
    if chosen.is_empty() {
        println!("No provider selected; gateway setup skipped.");
        return Ok(None);
    }
    let (mut credentials, mut deployments) = (Vec::new(), Vec::new());
    for (provider, variable, auth) in chosen {
        let name = terminal
            .ask(&format!("Deployment name for {provider} [{provider}]: "))
            .await
            .map_err(io)?;
        let name = Some(name.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or(provider);
        let credential = format!("{provider}-key");
        credentials.push(serde_json::json!({"name": credential, "provider": provider, "source": {"local_env": variable}}));
        deployments.push(
            serde_json::json!({"name": name, "adapter": provider, "auth": auth(&credential)}),
        );
    }
    let document = serde_json::json!({"credentials": credentials, "deployments": deployments});
    let apply = serde_json::from_value::<AuthoringApply>(document)
        .map_err(|_| dev_error("gateway", "a deployment name is invalid; use 3-64 lowercase letters, digits, '_' or '-', starting with a letter"))?
        .resolve(&Environment::Process)
        .map_err(|_| dev_error("gateway", "the selected provider keys did not form a valid gateway document; rerun or pass --skip-gateway"))?;
    let names: Vec<String> = apply
        .deployments
        .iter()
        .map(|deployment| deployment.name.to_string())
        .collect();
    let confirm = terminal
        .ask(&format!(
            "Apply deployments {} (an existing deployment or credential with the same name is replaced)? [Y/n]: ",
            names.join(", ")
        ))
        .await
        .map_err(io)?;
    Ok((!confirm.trim().eq_ignore_ascii_case("n")).then_some(apply))
}

/// Without a terminal reader there is nothing to offer.
///
/// # Errors
/// Never fails.
#[cfg(not(unix))]
async fn offer_gateway() -> Result<Option<ProviderDeploymentsApply>, WyrdCliError> {
    Ok(None)
}

/// Assemble a client from the saved settings with the ordinary credential
/// precedence, addressed to the selected `endpoint` and `grpc` listeners,
/// and return it once [`proven`]. Gateway setup uses it after the tenant is
/// saved; the startup preflight uses [`saved_key_config`] instead.
///
/// # Errors
/// Returns redacted guidance for unusable configuration or credentials.
async fn saved_client(endpoint: &str, grpc: &str) -> Result<WyrdClient, WyrdCliError> {
    let directory = Environment::Process.config_dir().ok_or_else(|| {
        dev_error(
            "local persistence",
            "set WYRD_CONFIG_HOME, XDG_CONFIG_HOME, or HOME",
        )
    })?;
    let environment = Environment::Fixed(HashMap::from([(
        "WYRD_CONFIG_HOME".to_owned(),
        directory.to_string_lossy().into_owned(),
    )]));
    let global = GlobalConfig::load_in(&environment).map_err(map_client_error)?;
    proven(ClientConfig::from_environment(
        environment,
        &global,
        Some(endpoint),
        Some(grpc),
    ))
    .await
}

/// A client configuration presenting exactly the saved `key` to `endpoint`
/// and `grpc`: no tenant selector, saved login, ambient credential, or disk
/// token cache can substitute another identity or touch protected files.
fn saved_key_config(endpoint: &str, grpc: &str, key: SecretString) -> ClientConfig {
    ClientConfig {
        credential: Some(key),
        ..ClientConfig::from_environment(
            Environment::Fixed(HashMap::new()),
            &GlobalConfig::default(),
            Some(endpoint),
            Some(grpc),
        )
    }
}

/// Build a client from `config` and prove the ready server accepts its
/// credential with a token exchange and a bounded tenant read.
///
/// # Errors
/// Returns saved-credential guidance when the credential is unusable,
/// refused at exchange, or refused by the tenant read.
async fn proven(config: ClientConfig) -> Result<WyrdClient, WyrdCliError> {
    let client = WyrdClient::with_config(config)
        .map_err(|_| dev_error("saved credential", "the active tenant has no usable saved credential or its configuration selects another identity; restore its key, correct the selector, or explicitly recover tenant administration through the platform"))?;
    client.access_token().await.map_err(|_| dev_error("saved credential", "the tenant is active but its saved key is missing, invalid, or expired; restore that key or explicitly recover tenant administration through the platform"))?;
    Cards::connect_with(&client).await?.list(ListCardsRequest {
            kind: None, name: None, version_range: None,
            status: None, filter: None, include_prerelease: false,
            limit: Some(1), cursor: None, order: None,
        }).await
            .map_err(|_| dev_error("saved credential", "the ready server refused a fresh client's saved credential; restore the requested tenant's key or explicitly recover its administration"))?;
    Ok(client)
}

/// Construct a stable local-stage error with static, secret-free recovery.
fn dev_error(stage: &'static str, recovery: &'static str) -> WyrdCliError {
    WyrdCliError::ServerDev {
        stage,
        recovery,
        log: None,
    }
}

/// Wait for an operating-system interruption without detaching any child.
///
/// # Errors
/// Returns the IO error if a signal listener cannot be registered.
async fn interruption() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminated =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminated.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

#[cfg(test)]
mod tests {
    //! Gateway summary classification.

    use super::*;

    /// Stored names are existing, an empty read is not configured, and a
    /// failed read is unknown rather than absent; JSON carries the text facts.
    ///
    /// # Panics
    /// Panics when a read maps to the wrong summary, the status or detail
    /// text differs, or serialization fails or differs from the text.
    #[test]
    fn gateway_summary_distinguishes_empty_and_failed_reads() {
        let existing = GatewaySummary::read::<()>(Ok(vec!["openai".to_owned()]));
        assert_eq!(existing.status(), "configured");
        assert_eq!(existing.detail(), "openai (existing)");
        assert_eq!(
            serde_json::to_value(&existing).expect("serializes"),
            serde_json::json!("configured: openai (existing)")
        );
        assert_eq!(
            GatewaySummary::read::<()>(Ok(Vec::new())),
            GatewaySummary::NotConfigured
        );
        assert_eq!(GatewaySummary::read(Err(())), GatewaySummary::Unknown);
    }
}
