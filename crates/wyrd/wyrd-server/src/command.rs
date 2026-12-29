//! Shared synchronous command entry for Wyrd server executables.
//!
//! Dispatches Monty worker subprocesses before Tokio, Clap, or telemetry are
//! initialized, runs operator subcommands (`init`, `recover-root`, `migrate`,
//! `setup`, `check-spa`), and launches the serving process with an optional
//! public request setup hook.

use std::io::Write;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use secrecy::{ExposeSecret, SecretString};
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::HttpConfig;
use wyrd_client::{Platform, WyrdClient};
use wyrd_server_foundation::ServeMode;
use wyrd_server_platform::platform::provisioning::LocalAdmin;
use wyrd_server_verification::hosted::worker;
use wyrd_spec::auth::{
    CreateTenantRequest, RegisterPlatformAdminRequest, SecretBearer, TenantHumanAdmin,
};
use wyrd_sql::dsn::ResolvedDsns;
use wyrd_sql::pool::build_pool;
use wyrd_sql::queries::auth::owner_invitations::list_tenants;
use wyrd_sql::{MIGRATION_LEASE_WAIT, OperatorPool, PoolConfig, SqlError, WyrdPostgres};
use zeroize::Zeroize as _;

use crate::allocator::ProcessMemory;
use crate::app::{BootExit, PublicSetup, run_with_public_setup};
use crate::boot::ServerBootError;
use crate::boot::init::{InitError, initialize_platform_root, issue_platform_root_credential};

/// Exit code for configuration or operator-input refusals (`EX_CONFIG`).
const EX_CONFIG: u8 = 78;

/// Exit code for fatal runtime or boot errors (`EX_SOFTWARE`).
const EX_SOFTWARE: u8 = 70;

/// Environment variable carrying an existing platform credential.
const PLATFORM_CREDENTIAL_ENV: &str = "WYRD_PLATFORM_CREDENTIAL";

/// Wyrd control-plane server.
#[derive(Debug, Parser)]
#[command(name = "wyrd-server", version, about = "Wyrd control-plane server")]
struct Cli {
    /// Optional operator subcommand; when absent, the process runs the server.
    #[command(subcommand)]
    command: Option<Command>,
    /// Transport to serve (overrides config `serve.mode` when set).
    #[arg(long, value_enum, global = true)]
    mode: Option<ServeMode>,
}

/// Operator subcommands. The absent arm runs the server.
#[derive(Debug, Subcommand)]
enum Command {
    /// Establish this deployment's platform administrative root.
    ///
    /// Run once per deployment. Prints the root credential to this terminal
    /// and nowhere else; it cannot be retrieved afterwards.
    Init,
    /// Issue a replacement credential for this deployment's existing root.
    ///
    /// The recovery of last resort, for a deployment that has lost every
    /// platform credential. Requires this machine's database access, creates no
    /// identity, and leaves the root's other credentials alone. Prints the new
    /// credential to this terminal and nowhere else.
    RecoverRoot,
    /// Apply the Wyrd and Vala schema migrations, validate them, and exit.
    ///
    /// Run once per release before serving, as the platform login
    /// (`WYRD_PLATFORM_DATABASE_URL`, else `WYRD_DATABASE_URL`), which then
    /// owns Wyrd's objects. Serving processes never run DDL and refuse to
    /// start until this has succeeded.
    Migrate,
    /// Make a fresh deployment usable: platform root, first tenant, and that
    /// tenant's administrative credential.
    ///
    /// Idempotent. Rerunning after the tenant is active changes nothing and
    /// discloses nothing. Each credential is printed exactly once.
    Setup(SetupArgs),
    /// Verify in-process that compiled SPA assets are embedded and servable.
    ///
    /// Exercises `SpaAssets::embedded().router()` locally without starting
    /// Postgres, storage, or any network listener. Used by installer staging,
    /// release bundle verification, and image checks.
    CheckSpa,
}

/// Inputs to [`Command::Setup`].
#[derive(Debug, Args)]
struct SetupArgs {
    /// URL-safe slug of the first tenant.
    #[arg(long)]
    tenant: String,
    /// Display name of the first tenant. Defaults to the slug.
    #[arg(long)]
    display_name: Option<String>,
    /// Running Wyrd server that provisions the tenant through its platform API.
    #[arg(long, env = "WYRD_SERVER_URL", default_value = "http://127.0.0.1:8080")]
    server: String,
    /// Username of the tenant's first human administrator, who signs in with
    /// a password and needs neither SMTP nor an identity provider.
    #[arg(long)]
    admin_username: String,
    /// Read the administrator password from the first line of stdin instead
    /// of a hidden terminal prompt.
    #[arg(long)]
    admin_password_stdin: bool,
    /// Optional profile email for the administrator. It stays unverified.
    #[arg(long)]
    admin_email: Option<String>,
}

/// Enables continuous tracking when `TRACKING_ENV` is exact `"1"`, dropping the `OsString` first.
#[cfg(feature = "bench")]
fn enable_startup_allocation_tracking() {
    if std::env::var_os(wyrd_benchmark::allocation::TRACKING_ENV).as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        wyrd_benchmark::allocation::enable();
    }
}

/// Dispatches a Monty worker subprocess or activates startup allocation
/// tracking before invoking `serve`.
///
/// The worker check runs before any Tokio runtime, CLI parsing, or telemetry
/// exists, so a worker process holds only the interpreter thread and its own
/// heap count.
pub fn run_process_entry(
    committed_bytes: fn() -> u64,
    serve: impl FnOnce() -> ExitCode,
) -> ExitCode {
    if let Some(code) = worker::dispatch(committed_bytes) {
        return code;
    }
    #[cfg(feature = "bench")]
    enable_startup_allocation_tracking();
    serve()
}

/// Run the binary as a Monty pool worker when spawned with
/// [`worker::SUBPROCESS_ARG`], and as the Wyrd server CLI otherwise.
///
/// Operator subcommands (`init`, `recover-root`, `migrate`, `setup`,
/// `check-spa`) bypass `public_setup` and Oracle RSS registration. Serving
/// registers `memory.peak_rss_bytes` and passes `public_setup` into the shared
/// server startup sequence. Configuration refusals exit with code `78` and
/// fatal boot errors exit with code `70`.
///
/// # Panics
/// Panics if the Tokio multi-threaded runtime cannot be constructed.
pub fn run(memory: ProcessMemory, public_setup: Option<PublicSetup>) -> ExitCode {
    run_process_entry(memory.committed_bytes, || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build Tokio runtime");
        runtime.block_on(server_main(memory, public_setup))
    })
}

/// Parse CLI arguments and execute the selected command or serving loop.
async fn server_main(memory: ProcessMemory, public_setup: Option<PublicSetup>) -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        None => {
            bifrost_oracle::oracle::register_process_rss_sampler(memory.peak_rss_bytes);
            Box::pin(run_with_public_setup(
                cli.mode,
                memory.committed_bytes,
                public_setup,
            ))
            .await
        }
        Some(Command::Init) => init().await,
        Some(Command::RecoverRoot) => recover_root().await,
        Some(Command::Migrate) => migrate().await,
        Some(Command::Setup(args)) => setup(args).await,
        Some(Command::CheckSpa) => check_spa().await,
    };

    map_exit(result)
}

/// Map a command or boot outcome to its process exit code, reporting errors to
/// stderr with any stable catalog code intact.
fn map_exit(result: Result<(), BootExit>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(BootExit::Config(err)) => {
            eprintln!("wyrd-server: config error: {err}");
            ExitCode::from(EX_CONFIG)
        }
        Err(BootExit::Other(err)) => {
            match stable_code(err.as_ref()) {
                Some(code) => eprintln!("wyrd-server: fatal error [{code}]: {err}"),
                None => eprintln!("wyrd-server: fatal error: {err}"),
            }
            ExitCode::from(EX_SOFTWARE)
        }
    }
}

/// Returns the stable catalog code a boxed boot failure carries, if any.
///
/// Boot failures reach the top-level dispatcher type-erased, and
/// `ServerBootError::Sql` is transparent, so its `source()` skips the
/// `SqlError` itself. Recovering the code here is what lets an operator, or a
/// startup script, match a schema refusal on `WYRD_SQL_503_SCHEMA_NOT_READY`
/// rather than on prose.
fn stable_code(err: &(dyn std::error::Error + Send + Sync + 'static)) -> Option<&'static str> {
    if let Some(sql) = err.downcast_ref::<SqlError>() {
        return Some(sql.code());
    }
    match err.downcast_ref::<ServerBootError>()? {
        ServerBootError::Sql(sql) => Some(sql.code()),
        _ => None,
    }
}

/// Verify in-process that this binary embeds a servable Vite SPA bundle.
///
/// # Errors
/// Returns [`BootExit::Other`] when the binary was built without embedded SPA
/// assets or when the embedded shell / referenced script fails verification.
async fn check_spa() -> Result<(), BootExit> {
    crate::http::spa::SpaAssets::embedded()
        .verify_embedded()
        .await
        .map_err(|reason| BootExit::Other(Box::new(std::io::Error::other(reason))))?;
    println!("Embedded SPA assets verified.");
    Ok(())
}

/// Establish the deployment's administrative root and print its credential.
///
/// # Errors
/// Returns [`BootExit::Config`] when the platform-admin DSN is missing or the
/// operator pool cannot be opened, and [`BootExit::Other`] when establishing
/// the root fails.
async fn init() -> Result<(), BootExit> {
    let pool = operator_pool().await?;
    initialize_platform_root(&pool, &mut std::io::stdout().lock())
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    Ok(())
}

/// Issue a replacement credential for the existing administrative root.
///
/// # Errors
/// Returns [`BootExit::Config`] when the platform-admin DSN is missing or the
/// operator pool cannot be opened, and [`BootExit::Other`] when issuing the
/// replacement fails.
async fn recover_root() -> Result<(), BootExit> {
    let pool = operator_pool().await?;
    let credential = issue_platform_root_credential(&pool)
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;

    println!("Replacement platform administrative credential:");
    println!("{}", credential.expose_secret());
    println!("Store this credential securely. It cannot be retrieved again.");
    println!("The root's other credentials are untouched; retire them if they are lost.");
    Ok(())
}

/// Apply every embedded Wyrd then Vala migration as the platform login.
///
/// # Errors
/// Returns [`BootExit::Config`] when the database URLs are missing or invalid,
/// and [`BootExit::Other`] when the pool cannot connect, the lease stays held
/// past its bound, a migration fails, or post-migration validation fails.
async fn migrate() -> Result<(), BootExit> {
    let dsns = ResolvedDsns::from_env().map_err(|e| BootExit::Config(Box::new(e)))?;
    let owner = build_pool(
        dsns.platform().expose_secret(),
        PoolConfig::migrator_from_env(),
    )
    .await
    .map(OperatorPool::from)
    .map_err(|e| BootExit::Other(Box::new(SqlError::Connect(e))))?;
    let result = async {
        let mut lease = owner.migration_lease(MIGRATION_LEASE_WAIT).await?;
        let migrated = async {
            wyrd_sql::migrate(&mut lease).await?;
            vala_sql::migrate(&mut lease).await?;
            wyrd_sql::verify_schema(&owner).await?;
            vala_sql::verify_schema(&owner).await
        }
        .await;
        let released = lease.release().await;
        migrated.and(released)
    }
    .await;
    owner.pool().close().await;
    result.map_err(|e| BootExit::Other(Box::new(e)))?;
    println!("Wyrd and Vala schemas are migrated and valid.");
    Ok(())
}

/// Establish the platform root if absent, then provision the first tenant.
///
/// # Errors
/// Returns [`BootExit::Config`] when the DSNs are missing, the slug is invalid,
/// the administrator password or input is refused, or the root exists and
/// `WYRD_PLATFORM_CREDENTIAL` is unset. Returns [`BootExit::Other`] when
/// directory read, root initialization, session exchange, or tenant
/// provisioning fails.
async fn setup(args: SetupArgs) -> Result<(), BootExit> {
    let slug = args
        .tenant
        .parse()
        .map_err(|e| BootExit::Config(Box::new(e)))?;
    let pool = operator_pool().await?;
    let existing = list_tenants(&pool, None, None, None, None)
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?
        .into_iter()
        .map(|row| row.tenant)
        .find(|row| row.slug == args.tenant && row.status == "active");
    if let Some(row) = existing {
        println!(
            "Tenant `{}` ({}) is already set up; nothing to do.",
            row.slug, row.data_tenant_id
        );
        return Ok(());
    }

    let human_admin = TenantHumanAdmin {
        username: args.admin_username,
        password: SecretBearer::new(
            admin_password(args.admin_password_stdin)
                .map_err(|e| BootExit::Config(Box::new(e)))?
                .expose_secret()
                .to_owned(),
        ),
        email: args.admin_email,
    };
    LocalAdmin::check(&human_admin).map_err(|e| BootExit::Config(Box::new(e)))?;

    let credential = root_credential(&pool).await?;
    let client = WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: args.server.trim_end_matches('/').to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(credential),
        ..ClientConfig::default()
    })
    .map_err(|e| BootExit::Other(Box::new(e)))?;
    let platform = Platform::connect_with(&client)
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    ensure_platform_human_admin(
        &platform,
        &human_admin.username.trim().to_ascii_lowercase(),
        &human_admin.password,
    )
    .await?;
    let created = platform
        .create_tenant(&CreateTenantRequest {
            slug,
            display_name: args.display_name.unwrap_or_else(|| args.tenant.clone()),
            human_admin: Some(human_admin),
        })
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    println!("tenant_id: {}", created.tenant.id);
    println!("slug: {}", created.tenant.slug);
    println!("admin_principal_id: {}", created.admin.principal_id);
    println!("admin_credential: {}", created.admin.credential.expose());
    println!("This is the only time the tenant credential is shown. Store it now.");
    if let Some(human) = created.human_admin {
        println!("admin_username: {}", human.username);
        println!("login_url: {}", human.login_url);
    }
    Ok(())
}

/// Register the initial human platform administrator when none exists yet.
///
/// # Errors
/// Returns [`BootExit::Other`] when listing or registering the platform
/// administrator fails.
async fn ensure_platform_human_admin(
    platform: &Platform,
    username: &str,
    password: &SecretBearer,
) -> Result<(), BootExit> {
    let existing = platform
        .list_admins()
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    if existing
        .principals
        .iter()
        .any(|principal| principal.principal_kind == "user")
    {
        return Ok(());
    }
    platform
        .register_admin(&RegisterPlatformAdminRequest {
            name: username.to_owned(),
            match_claim: None,
            password: Some(password.clone()),
        })
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    Ok(())
}

/// The administrator password: the first line of stdin when `from_stdin`,
/// else typed at a terminal prompt with echo off.
///
/// # Errors
/// Returns an IO error when stdin cannot be read, when it is not a terminal
/// and `from_stdin` is unset, or when the terminal's echo cannot be changed.
fn admin_password(from_stdin: bool) -> std::io::Result<SecretString> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
    use std::io::{BufRead as _, IsTerminal as _};

    let stdin = std::io::stdin();
    let mut line = String::new();
    if from_stdin {
        stdin.lock().read_line(&mut line)?;
    } else {
        if !stdin.is_terminal() {
            return Err(std::io::Error::other(
                "stdin is not a terminal to prompt for the administrator password; \
                 pass --admin-password-stdin and write the password to stdin",
            ));
        }
        eprint!("Administrator password: ");
        let shown = tcgetattr(&stdin)?;
        let mut hidden = shown.clone();
        hidden.local_modes.remove(LocalModes::ECHO);
        tcsetattr(&stdin, OptionalActions::Now, &hidden)?;
        let read = stdin.lock().read_line(&mut line);
        let restored = tcsetattr(&stdin, OptionalActions::Now, &shown);
        eprintln!();
        read?;
        restored?;
    }
    let password = SecretString::from(line.trim_end_matches(['\r', '\n']).to_owned());
    line.zeroize();
    Ok(password)
}

/// Initialize the platform root, or read the operator's existing credential.
///
/// # Errors
/// Returns [`BootExit::Config`] when the root already exists and
/// `WYRD_PLATFORM_CREDENTIAL` is unset, and [`BootExit::Other`] when
/// initialization fails or disclosed no credential.
async fn root_credential(pool: &OperatorPool) -> Result<SecretString, BootExit> {
    let mut tee = Tee {
        terminal: std::io::stdout().lock(),
        captured: Vec::new(),
    };
    match initialize_platform_root(pool, &mut tee).await {
        Ok(()) => String::from_utf8_lossy(&tee.captured)
            .lines()
            .find(|line| line.starts_with("wyrd_global_"))
            .map(|line| SecretString::from(line.to_owned()))
            .ok_or_else(|| {
                BootExit::Other(Box::new(std::io::Error::other(
                    "initialization disclosed no platform credential",
                )))
            }),
        Err(InitError::AlreadyInitialized) => std::env::var(PLATFORM_CREDENTIAL_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .map(SecretString::from)
            .ok_or_else(|| {
                BootExit::Config(Box::new(std::io::Error::other(
                    "the platform root already exists; set WYRD_PLATFORM_CREDENTIAL \
                     (or run `wyrd-server recover-root`) to continue setup",
                )))
            }),
        Err(error) => Err(BootExit::Other(Box::new(error))),
    }
}

/// Writer that shows the root disclosure on the terminal and keeps a copy.
struct Tee<W> {
    /// Operator terminal receiving the disclosure.
    terminal: W,
    /// In-memory copy read back by [`root_credential`].
    captured: Vec<u8>,
}

impl<W: Write> Write for Tee<W> {
    /// Write to the terminal first, then capture exactly the bytes it accepted.
    ///
    /// # Errors
    /// Returns the terminal's IO error unchanged; nothing is captured then.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.terminal.write(buf)?;
        self.captured.extend_from_slice(&buf[..written]);
        Ok(written)
    }

    /// Flush the terminal; the in-memory copy needs no flushing.
    ///
    /// # Errors
    /// Returns the terminal's flush IO error unchanged.
    fn flush(&mut self) -> std::io::Result<()> {
        self.terminal.flush()
    }
}

/// Open the deployment's cross-tenant platform boundary from the environment.
///
/// # Errors
/// Returns [`BootExit::Config`] when `WYRD_DATABASE_URL` is missing or a
/// serving DSN is invalid, and [`BootExit::Other`] when the connection cannot
/// be established or the schema has not been migrated by `wyrd-server migrate`.
async fn operator_pool() -> Result<OperatorPool, BootExit> {
    let dsns = ResolvedDsns::from_env().map_err(|e| BootExit::Config(Box::new(e)))?;
    let postgres = WyrdPostgres::connect_from_dsns(&dsns)
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    postgres
        .validate_schema()
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    postgres.operator_pool().ok_or_else(|| {
        BootExit::Config(Box::new(std::io::Error::other(
            "platform control plane is not configured; set the platform-admin DSN",
        )))
    })
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use super::{EX_CONFIG, EX_SOFTWARE, map_exit, stable_code};
    use crate::app::BootExit;
    use crate::boot::ServerBootError;
    use wyrd_sql::SqlError;

    /// `stable_code` recovers `SqlError` codes both directly and through
    /// `ServerBootError::Sql`, while returning `None` for uncoded errors.
    ///
    /// # Panics
    /// Panics when `stable_code` fails to extract an expected SQL error code
    /// or misclassifies an uncoded error.
    #[test]
    fn stable_code_recovers_sql_and_boot_error_codes() {
        let direct = SqlError::SchemaNotReady {
            detail: "missing migrations".to_owned(),
        };
        assert_eq!(stable_code(&direct), Some("WYRD_SQL_503_SCHEMA_NOT_READY"));

        let wrapped = ServerBootError::Sql(SqlError::SchemaNotReady {
            detail: "missing migrations".to_owned(),
        });
        assert_eq!(stable_code(&wrapped), Some("WYRD_SQL_503_SCHEMA_NOT_READY"));

        let generic = std::io::Error::other("plain io error");
        assert_eq!(stable_code(&generic), None);
    }

    /// Exit mapping preserves `0` on success, `78` on config refusals, and
    /// `70` on fatal boot errors.
    ///
    /// # Panics
    /// Panics when `map_exit` maps any outcome to a different process exit code.
    #[test]
    fn exit_mapping_preserves_status_codes() {
        assert_eq!(map_exit(Ok(())), ExitCode::SUCCESS);
        assert_eq!(
            map_exit(Err(BootExit::Config("bad config".into()))),
            ExitCode::from(EX_CONFIG)
        );
        assert_eq!(
            map_exit(Err(BootExit::Other("fatal boot".into()))),
            ExitCode::from(EX_SOFTWARE)
        );
    }
}
