use std::alloc::{GlobalAlloc, Layout};
use std::io::Write;

use clap::{Args, Parser, Subcommand};
use mimalloc::MiMalloc;
use secrecy::{ExposeSecret, SecretString};
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::HttpConfig;
use wyrd_client::{Platform, WyrdClient};
use wyrd_server_platform::platform::provisioning::LocalAdmin;
use wyrd_spec::auth::{
    CreateTenantRequest, RegisterPlatformAdminRequest, SecretBearer, TenantHumanAdmin,
};
use wyrd_sql::OperatorPool;
use wyrd_sql::queries::platform::tenants::list_tenants;
use zeroize::Zeroize as _;

use wyrd_server::ServerBootError;
use wyrd_server::app::{BootExit, run};
use wyrd_server::boot::init::{
    InitError, initialize_platform_root, issue_platform_root_credential,
};
use wyrd_server_foundation::ServeMode;
use wyrd_server_verification::hosted::worker;
use wyrd_sql::dsn::ResolvedDsns;
use wyrd_sql::pool::build_pool;
use wyrd_sql::{MIGRATION_LEASE_WAIT, PoolConfig, SqlError, WyrdPostgres};

/// Process-wide allocator for the server binary and its Monty workers.
///
/// mimalloc serves every allocation; a worker process also counts its heap
/// against its session's memory budget (see [`worker`]). Only the `wyrd-server`
/// crate references mimalloc (this binary installs the global allocator and
/// `wyrd_server::app::allocator` owns its purge helpers); no shared or client
/// library depends on mimalloc, so embedders such as the Python SDK never link
/// mimalloc or its load-time initialization.
#[global_allocator]
static GLOBAL: CountingMiMalloc = CountingMiMalloc;

/// mimalloc, plus the worker's live-byte count that enforces Monty's memory
/// limits and a null check that ends a worker deliberately. A `bench` build
/// also reports each allocation and free to the heap sampler, which ignores
/// them until a benchmark starts it.
///
/// Counting starts in `main`, after the runtime's few pre-`main`
/// allocations, so a free of one of those saturates the count at zero rather
/// than wrapping; the count can undercount by at most those bytes.
struct CountingMiMalloc;

/// Accounting callbacks executed by [`CountingMiMalloc`].
///
/// Keeping them in one constant struct lets unit tests exercise the exact
/// allocation, resize, failure-rollback, and sampler ordering paths without
/// forcing mimalloc to fail.
struct AllocOps {
    /// Tentatively charges `size` bytes to the Monty worker budget.
    charge: fn(usize),
    /// Refunds `size` bytes to the Monty worker budget.
    refund: fn(usize),
    /// Handles a null return from the underlying allocator.
    refused: fn(usize),
    /// Records a successful `alloc(size)` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_alloc: fn(usize),
    /// Records a successful `alloc_zeroed(size)` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_alloc_zeroed: fn(usize),
    /// Records a failed `alloc` or `alloc_zeroed` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_alloc_failed: fn(),
    /// Records a successful `realloc(old_size, new_size)` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_realloc: fn(usize, usize),
    /// Records a failed `realloc` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_realloc_failed: fn(),
    /// Records a `dealloc(size)` when `bench` is enabled.
    #[cfg(feature = "bench")]
    exact_dealloc: fn(usize),
    /// Reports a live allocation to the heap sampler when `bench` is enabled.
    #[cfg(feature = "bench")]
    heap_alloc: fn(*mut u8, usize),
    /// Reports a freed allocation to the heap sampler when `bench` is enabled.
    #[cfg(feature = "bench")]
    heap_free: fn(*mut u8),
}

/// Production accounting callbacks for [`CountingMiMalloc`].
const PROD_OPS: AllocOps = AllocOps {
    charge: worker::charge,
    refund: worker::refund,
    refused: worker::refused,
    #[cfg(feature = "bench")]
    exact_alloc: wyrd_benchmark::allocation::allocated,
    #[cfg(feature = "bench")]
    exact_alloc_zeroed: wyrd_benchmark::allocation::allocated_zeroed,
    #[cfg(feature = "bench")]
    exact_alloc_failed: wyrd_benchmark::allocation::alloc_failed,
    #[cfg(feature = "bench")]
    exact_realloc: wyrd_benchmark::allocation::reallocated,
    #[cfg(feature = "bench")]
    exact_realloc_failed: wyrd_benchmark::allocation::realloc_failed,
    #[cfg(feature = "bench")]
    exact_dealloc: wyrd_benchmark::allocation::deallocated,
    #[cfg(feature = "bench")]
    heap_alloc: wyrd_benchmark::heap::allocated,
    #[cfg(feature = "bench")]
    heap_free: wyrd_benchmark::heap::freed,
};

/// Executes `allocate` with worker-budget charge/rollback and benchmark hooks.
#[inline]
fn run_alloc(
    layout: Layout,
    zeroed: bool,
    ops: &AllocOps,
    allocate: impl FnOnce(Layout) -> *mut u8,
) -> *mut u8 {
    let size = layout.size();
    (ops.charge)(size);
    let ptr = allocate(layout);
    if ptr.is_null() {
        (ops.refund)(size);
        (ops.refused)(size);
        #[cfg(feature = "bench")]
        (ops.exact_alloc_failed)();
    } else {
        #[cfg(feature = "bench")]
        if zeroed {
            (ops.exact_alloc_zeroed)(size);
        } else {
            (ops.exact_alloc)(size);
        }
        #[cfg(feature = "bench")]
        (ops.heap_alloc)(ptr, size);
    }
    #[cfg(not(feature = "bench"))]
    let _ = zeroed;
    ptr
}

/// Executes `resize` while preserving old live accounting, sampler ownership,
/// and worker budget on failure.
#[inline]
fn run_realloc(
    ptr: *mut u8,
    layout: Layout,
    new_size: usize,
    ops: &AllocOps,
    resize: impl FnOnce(*mut u8, Layout, usize) -> *mut u8,
) -> *mut u8 {
    let old_size = layout.size();
    let growth = new_size.checked_sub(old_size).filter(|&delta| delta > 0);
    if let Some(delta) = growth {
        (ops.charge)(delta);
    }
    let new_ptr = resize(ptr, layout, new_size);
    if new_ptr.is_null() {
        if let Some(delta) = growth {
            (ops.refund)(delta);
        }
        (ops.refused)(new_size);
        #[cfg(feature = "bench")]
        (ops.exact_realloc_failed)();
        return new_ptr;
    }
    if new_size < old_size {
        (ops.refund)(old_size - new_size);
    }
    #[cfg(feature = "bench")]
    {
        (ops.exact_realloc)(old_size, new_size);
        (ops.heap_free)(ptr);
        (ops.heap_alloc)(new_ptr, new_size);
    }
    new_ptr
}

/// Runs worker-budget refund and benchmark hooks before freeing `ptr`.
#[inline]
fn run_dealloc(ptr: *mut u8, layout: Layout, ops: &AllocOps) {
    (ops.refund)(layout.size());
    #[cfg(feature = "bench")]
    {
        (ops.exact_dealloc)(layout.size());
        (ops.heap_free)(ptr);
    }
    #[cfg(not(feature = "bench"))]
    let _ = ptr;
}

// SAFETY: every method forwards its arguments unchanged to `MiMalloc` and
// returns what `MiMalloc` returned (or diverges). No pointer is fabricated,
// aliased or freed here, so this upholds exactly the invariants `MiMalloc`
// upholds.
#[expect(
    unsafe_code,
    reason = "a global allocator is unsafe; the counting it adds is safe"
)]
unsafe impl GlobalAlloc for CountingMiMalloc {
    /// Charge `layout` to a worker's budget, then allocate it from mimalloc.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        run_alloc(layout, false, &PROD_OPS, |layout| unsafe {
            MiMalloc.alloc(layout)
        })
    }

    /// Refund `layout` to a worker's budget, then free it through mimalloc.
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        run_dealloc(ptr, layout, &PROD_OPS);
        // SAFETY: `ptr` came from our `alloc`/`realloc` with this same `layout`.
        unsafe { MiMalloc.dealloc(ptr, layout) };
    }

    /// Charge `layout`, then take mimalloc's pre-zeroed allocation.
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` comes from the caller and is forwarded unchanged.
        run_alloc(layout, true, &PROD_OPS, |layout| unsafe {
            MiMalloc.alloc_zeroed(layout)
        })
    }

    /// Charge growth before resizing, refund shrink only after success, and
    /// preserve old sampler/budget/live state if `MiMalloc.realloc` fails.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `ptr`/`layout` describe a live block from this allocator, and
        // `new_size` is the caller's — all forwarded unchanged.
        run_realloc(
            ptr,
            layout,
            new_size,
            &PROD_OPS,
            |ptr, layout, size| unsafe { MiMalloc.realloc(ptr, layout, size) },
        )
    }
}

/// Portable process memory snapshot from `mi_process_info`:
/// `(current_rss_bytes, peak_rss_bytes, committed_bytes)`.
fn mi_process_memory_info() -> (u64, u64, u64) {
    let mut fields = [0_usize; 8];
    let [
        elapsed,
        user,
        system,
        rss,
        peak_rss,
        commit,
        peak_commit,
        faults,
    ] = &mut fields;
    // SAFETY: every argument points at a distinct live `usize`, which is all
    // `mi_process_info` writes through.
    #[expect(unsafe_code, reason = "mimalloc's statistics are a C API")]
    unsafe {
        libmimalloc_sys::mi_process_info(
            elapsed,
            user,
            system,
            rss,
            peak_rss,
            commit,
            peak_commit,
            faults,
        );
    }
    (
        u64::try_from(fields[3]).unwrap_or(u64::MAX),
        u64::try_from(fields[4]).unwrap_or(u64::MAX),
        u64::try_from(fields[5]).unwrap_or(u64::MAX),
    )
}

/// Bytes mimalloc has committed for this process: its aggregate commitment
/// statistic, which the release allocator keeps without detailed statistics.
///
/// The server samples it for process pressure and a worker reports it in its
/// telemetry; it overlaps the server's ledger and is never added to it.
fn committed_bytes() -> u64 {
    mi_process_memory_info().2
}

/// Portable OS peak resident set size (high-water mark) sampled via mimalloc's
/// `mi_process_info` for opt-in Oracle query diagnostics.
fn process_peak_rss_bytes() -> u64 {
    mi_process_memory_info().1
}

const EX_CONFIG: i32 = 78;
const EX_SOFTWARE: i32 = 70;

/// Wyrd control-plane server.
#[derive(Debug, Parser)]
#[command(name = "wyrd-server", version, about = "Wyrd control-plane server")]
struct Cli {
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
fn run_process_entry(serve: impl FnOnce()) -> std::process::ExitCode {
    if let Some(code) = worker::dispatch(committed_bytes) {
        return code;
    }
    #[cfg(feature = "bench")]
    enable_startup_allocation_tracking();
    serve();
    std::process::ExitCode::SUCCESS
}

/// Run the binary as a Monty pool worker when the pool spawned it with
/// [`worker::SUBPROCESS_ARG`], and as the Wyrd server otherwise.
///
/// The worker check runs before any runtime, CLI, or telemetry exists, so a
/// worker process holds only the interpreter thread and its own heap count.
fn main() -> std::process::ExitCode {
    // First, so the startup target covers the allocator, runtime, and CLI.
    let boot_started = std::time::Instant::now();
    // SAFETY: `main` runs once on the single OS main thread before any worker
    // threads or Tokio runtime exist.
    #[expect(
        unsafe_code,
        reason = "mimalloc option defaults require single-threaded main() startup"
    )]
    unsafe {
        wyrd_server::app::allocator::configure_mimalloc_purging();
    }
    run_process_entry(|| server_main(boot_started))
}

/// Dispatches the parsed CLI subcommand or installs serve-mode process hooks
/// before invoking `run_serve`.
///
/// # Errors
///
/// Returns [`BootExit`] if serving or an administrative subcommand fails.
async fn dispatch_command<F, Fut>(
    command: Option<Command>,
    mode: Option<ServeMode>,
    run_serve: F,
) -> Result<(), BootExit>
where
    F: FnOnce(Option<ServeMode>, fn() -> u64) -> Fut,
    Fut: std::future::Future<Output = Result<(), BootExit>>,
{
    match command {
        None => {
            wyrd_server::app::allocator::install_allocator_purge_hook();
            bifrost_oracle::oracle::register_process_rss_sampler(process_peak_rss_bytes);
            run_serve(mode, committed_bytes).await
        }
        Some(Command::Init) => init().await,
        Some(Command::RecoverRoot) => recover_root().await,
        Some(Command::Migrate) => migrate().await,
        Some(Command::Setup(args)) => setup(args).await,
        Some(Command::CheckSpa) => check_spa().await,
    }
}

/// Run the Wyrd server binary.
///
/// The CLI is parsed before any telemetry or serve initialization so the
/// default serve path stays exactly what it was before the administrative
/// subcommands existed; each subcommand owns its own exit code. `boot_started`
/// is when the process was entered.
///
/// # Panics
/// Panics when argument parsing fails, which `clap` reports to the terminal
/// before exiting.
#[tokio::main]
async fn server_main(boot_started: std::time::Instant) {
    // Parse the CLI before any telemetry/serve init so the serve path on the
    // `None` arm stays byte-for-byte today's `run()`.
    let cli = Cli::parse();
    let result = dispatch_command(cli.command, cli.mode, |mode, committed| {
        Box::pin(run(mode, committed, boot_started))
    })
    .await;

    let exit_code = match result {
        Ok(()) => 0,
        Err(BootExit::Config(err)) => {
            eprintln!("wyrd-server: config error: {err}");
            EX_CONFIG
        }
        Err(BootExit::Other(err)) => {
            match stable_code(err.as_ref()) {
                Some(code) => eprintln!("wyrd-server: fatal error [{code}]: {err}"),
                None => eprintln!("wyrd-server: fatal error: {err}"),
            }
            EX_SOFTWARE
        }
    };
    std::process::exit(exit_code);
}

/// Returns the stable catalog code a boxed boot failure carries, if any.
///
/// Boot failures reach `main` type-erased, and `ServerBootError::Sql` is
/// transparent, so its `source()` skips the `SqlError` itself. Recovering the
/// code here is what lets an operator, or a startup script, match a schema
/// refusal on `WYRD_SQL_503_SCHEMA_NOT_READY` rather than on prose.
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
    wyrd_server::http::spa::SpaAssets::embedded()
        .verify_embedded()
        .await
        .map_err(|reason| BootExit::Other(Box::new(std::io::Error::other(reason))))?;
    println!("Embedded SPA assets verified.");
    Ok(())
}

/// Establish the deployment's administrative root and print its credential.
///
/// Builds only the Postgres handles — never telemetry, storage, listeners, or
/// `AppState` — so initialization neither starts nor depends on a serving
/// surface. It deliberately does not load the serving configuration either: the
/// DSNs come from the environment, and validating query-engine settings here
/// would mean an operator could not establish the administrative root until the
/// whole serving surface was already configured.
///
/// The plaintext is written once to this process's stdout, which is the
/// operator's terminal rather than the server's log pipeline. Initialization
/// owns that write: it happens inside the transaction, so a terminal that
/// cannot take the secret leaves the deployment uninitialized rather than
/// durable and unadministrable.
///
/// # Errors
/// Returns [`BootExit::Config`] when the platform-admin DSN is missing or the
/// operator pool cannot be opened, and [`BootExit::Other`] when establishing
/// the root fails — including a deployment that is already initialized,
/// credential hashing, a stdout write or flush failure, and any Postgres write
/// or commit failure.
async fn init() -> Result<(), BootExit> {
    let pool = operator_pool().await?;
    initialize_platform_root(&pool, &mut std::io::stdout().lock())
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    Ok(())
}

/// Issue a replacement credential for the existing administrative root.
///
/// Shares initialization's shape for the same reasons: Postgres handles only, no
/// serving configuration, and the plaintext printed once to this terminal. It
/// differs in creating nothing — the root must already exist.
///
/// # Errors
/// Returns [`BootExit::Config`] when the platform-admin DSN is missing or the
/// operator pool cannot be opened, and [`BootExit::Other`] when issuing the
/// replacement fails — including a deployment whose root has never been
/// initialized, credential hashing, and any Postgres write or commit failure.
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
/// Builds one short-lived [`OperatorPool`] on the platform operator DSN
/// ([`ResolvedDsns::platform`]), so the platform login owns every object the
/// migrations create, and holds its database-wide
/// [`wyrd_sql::MigrationLease`] across the whole sequence: `wyrd_sql::migrate` (which
/// creates the `platform` and `wyrd` schemas Vala depends on), then
/// `vala_sql::migrate`, then both owners' schema contracts — the same checks
/// serving boot applies. A competing migrator waits at most
/// [`MIGRATION_LEASE_WAIT`] and then fails, so two release slots never
/// interleave. Migrations are idempotent, so rerunning after a partial failure
/// resumes safely.
///
/// # Errors
/// Returns [`BootExit::Config`] when the database URLs are missing or invalid, and
/// [`BootExit::Other`] when the pool cannot connect, the lease stays held past
/// its bound, a migration fails, or the post-migration validation does not
/// pass.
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

/// Environment variable carrying an existing platform credential.
const PLATFORM_CREDENTIAL_ENV: &str = "WYRD_PLATFORM_CREDENTIAL";

/// Establish the platform root if absent, then provision the first tenant.
///
/// Composes the existing owners rather than duplicating them: the root comes
/// from [`initialize_platform_root`], whose disclosure is teed to this terminal
/// inside its transaction, and the tenant is provisioned through the running
/// server's authenticated platform API, so authorization and audit are the
/// same as for any platform client. An already-active tenant with the slug
/// ends the command successfully without disclosing anything. When the root
/// already exists, the credential to act with comes from
/// `WYRD_PLATFORM_CREDENTIAL`.
///
/// The tenant's named human administrator is read and validated before the
/// root or the tenant is touched, so refused input claims nothing. Its
/// password comes from stdin or a hidden prompt and is never printed; a
/// resumed setup keeps the administrator an interrupted one created. When no
/// human platform administrator exists yet, setup also registers a separate
/// platform `user` principal with the same username and password so the
/// operator can sign in to `/platform` immediately without manual API setup.
///
/// # Errors
/// Returns [`BootExit::Config`] when the DSNs are missing, the slug is not a
/// valid tenant slug, the administrator password cannot be read or the
/// administrator input is refused, or the root exists and
/// `WYRD_PLATFORM_CREDENTIAL` is unset. Returns [`BootExit::Other`] when the directory read, root
/// initialization, the platform session exchange, or tenant provisioning
/// fails. A failure leaves every committed step in place for a rerun.
async fn setup(args: SetupArgs) -> Result<(), BootExit> {
    let slug = args
        .tenant
        .parse()
        .map_err(|e| BootExit::Config(Box::new(e)))?;
    let pool = operator_pool().await?;
    let existing = list_tenants(&pool, None, None)
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?
        .into_iter()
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
/// Keeps setup idempotent across interrupted runs: once any platform `user`
/// principal exists, its identity and password are left untouched.
///
/// # Errors
/// Returns [`BootExit::Other`] when listing, registering, or setting the
/// password for the platform administrator fails.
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
    let registered = platform
        .register_admin(&RegisterPlatformAdminRequest {
            name: username.to_owned(),
            match_claim: None,
        })
        .await
        .map_err(|e| BootExit::Other(Box::new(e)))?;
    platform
        .set_admin_password(&registered.principal_id, password.clone())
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
///
/// The terminal write and flush still happen inside initialization's
/// transaction, so the one-time disclosure guarantee is unchanged; the copy
/// lets setup continue with the credential it just minted.
struct Tee<W> {
    /// Operator terminal receiving the disclosure.
    terminal: W,
    /// In-memory copy read back by [`root_credential`].
    captured: Vec<u8>,
}

impl<W: Write> Write for Tee<W> {
    /// Write to the terminal first, then capture exactly the bytes it accepted.
    ///
    /// A partial terminal write captures only the accepted prefix, so the copy
    /// never holds bytes the operator did not see; `write_all` retries the rest.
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
/// The one thing both operator subcommands need and neither may take from a
/// serving surface: the DSNs come from the environment, so an operator with this
/// machine's database access can run either without the server running.
///
/// # Errors
/// Returns [`BootExit::Config`] when `WYRD_DATABASE_URL` is missing or a
/// serving DSN is invalid,
/// and [`BootExit::Other`] when the connection cannot be established or the
/// schema has not been migrated by `wyrd-server migrate`.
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
    use std::alloc::Layout;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{AllocOps, committed_bytes, run_alloc, run_dealloc, run_realloc};

    static CHARGED: AtomicUsize = AtomicUsize::new(0);
    static REFUNDED: AtomicUsize = AtomicUsize::new(0);
    static REFUSED: AtomicUsize = AtomicUsize::new(0);
    #[cfg(feature = "bench")]
    static EXACT_ALLOC: AtomicUsize = AtomicUsize::new(0);
    #[cfg(feature = "bench")]
    static EXACT_ZEROED: AtomicUsize = AtomicUsize::new(0);
    #[cfg(feature = "bench")]
    static EXACT_ALLOC_FAILED: AtomicUsize = AtomicUsize::new(0);
    #[cfg(feature = "bench")]
    static EXACT_REALLOC_NEW: AtomicUsize = AtomicUsize::new(0);
    #[cfg(feature = "bench")]
    static EXACT_REALLOC_FAILED: AtomicUsize = AtomicUsize::new(0);
    #[cfg(feature = "bench")]
    static EXACT_DEALLOC: AtomicUsize = AtomicUsize::new(0);
    #[cfg(feature = "bench")]
    static HEAP_ALLOC: AtomicUsize = AtomicUsize::new(0);
    #[cfg(feature = "bench")]
    static HEAP_FREE: AtomicUsize = AtomicUsize::new(0);

    const TEST_OPS: AllocOps = AllocOps {
        charge: |size| {
            CHARGED.fetch_add(size, Ordering::Relaxed);
        },
        refund: |size| {
            REFUNDED.fetch_add(size, Ordering::Relaxed);
        },
        refused: |size| {
            REFUSED.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_alloc: |size| {
            EXACT_ALLOC.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_alloc_zeroed: |size| {
            EXACT_ZEROED.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_alloc_failed: || {
            EXACT_ALLOC_FAILED.fetch_add(1, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_realloc: |_old, new| {
            EXACT_REALLOC_NEW.fetch_add(new, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_realloc_failed: || {
            EXACT_REALLOC_FAILED.fetch_add(1, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        exact_dealloc: |size| {
            EXACT_DEALLOC.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        heap_alloc: |_ptr, size| {
            HEAP_ALLOC.fetch_add(size, Ordering::Relaxed);
        },
        #[cfg(feature = "bench")]
        heap_free: |_ptr| {
            HEAP_FREE.fetch_add(1, Ordering::Relaxed);
        },
    };

    fn reset_test_counters() {
        CHARGED.store(0, Ordering::Relaxed);
        REFUNDED.store(0, Ordering::Relaxed);
        REFUSED.store(0, Ordering::Relaxed);
        #[cfg(feature = "bench")]
        {
            EXACT_ALLOC.store(0, Ordering::Relaxed);
            EXACT_ZEROED.store(0, Ordering::Relaxed);
            EXACT_ALLOC_FAILED.store(0, Ordering::Relaxed);
            EXACT_REALLOC_NEW.store(0, Ordering::Relaxed);
            EXACT_REALLOC_FAILED.store(0, Ordering::Relaxed);
            EXACT_DEALLOC.store(0, Ordering::Relaxed);
            HEAP_ALLOC.store(0, Ordering::Relaxed);
            HEAP_FREE.store(0, Ordering::Relaxed);
        }
    }

    /// The pressure sampler reads the allocator's live commitment, which
    /// always covers a touched block the process still holds.
    ///
    /// # Panics
    /// Panics when the reading is below the held 64 MiB block.
    #[test]
    fn committed_bytes_follow_touched_allocations() {
        const BLOCK: usize = 64 << 20;
        let block = std::hint::black_box(vec![1_u8; BLOCK]);
        let committed = committed_bytes();
        assert!(
            committed >= BLOCK as u64,
            "a held, touched {BLOCK}-byte block is committed: {committed}"
        );
        drop(block);
    }

    /// Failed `alloc`, failed `alloc_zeroed`, and failed `realloc` (growth
    /// and shrink) preserve the old live allocation, budget charge, and heap
    /// sampler entry; successful `realloc` updates them only after resize.
    ///
    /// # Panics
    /// Panics when any budget, exact-allocation, or sampler invariant drifts.
    #[test]
    fn counting_mimalloc_preserves_state_on_failures_and_updates_on_success() {
        static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = TEST_LOCK.lock().expect("test lock");
        let layout = Layout::from_size_align(128, 8).expect("layout");
        let fake_old = std::ptr::dangling_mut::<u8>();
        let fake_new = std::ptr::dangling_mut::<u8>().wrapping_add(8);

        // Failed alloc rolls back budget charge and skips success hooks.
        reset_test_counters();
        assert!(run_alloc(layout, false, &TEST_OPS, |_| std::ptr::null_mut()).is_null());
        assert_eq!(CHARGED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 128);
        #[cfg(feature = "bench")]
        {
            assert_eq!(EXACT_ALLOC.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_ALLOC_FAILED.load(Ordering::Relaxed), 1);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 0);
        }

        // Failed realloc growth rolls back tentative growth charge and never frees old sample.
        reset_test_counters();
        assert!(
            run_realloc(fake_old, layout, 256, &TEST_OPS, |_, _, _| {
                std::ptr::null_mut()
            })
            .is_null()
        );
        assert_eq!(CHARGED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 256);
        #[cfg(feature = "bench")]
        {
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 0);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_REALLOC_NEW.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_REALLOC_FAILED.load(Ordering::Relaxed), 1);
        }

        // Failed realloc shrink never refunds shrink or removes old sample.
        reset_test_counters();
        assert!(
            run_realloc(fake_old, layout, 64, &TEST_OPS, |_, _, _| {
                std::ptr::null_mut()
            })
            .is_null()
        );
        assert_eq!(CHARGED.load(Ordering::Relaxed), 0);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 0);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 64);
        #[cfg(feature = "bench")]
        {
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 0);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 0);
            assert_eq!(EXACT_REALLOC_FAILED.load(Ordering::Relaxed), 1);
        }

        // Successful realloc growth charges delta and rotates sampler entry.
        reset_test_counters();
        assert_eq!(
            run_realloc(fake_old, layout, 256, &TEST_OPS, |_, _, _| fake_new),
            fake_new
        );
        assert_eq!(CHARGED.load(Ordering::Relaxed), 128);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 0);
        assert_eq!(REFUSED.load(Ordering::Relaxed), 0);
        #[cfg(feature = "bench")]
        {
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 1);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 256);
            assert_eq!(EXACT_REALLOC_NEW.load(Ordering::Relaxed), 256);
            assert_eq!(EXACT_REALLOC_FAILED.load(Ordering::Relaxed), 0);
        }

        // Successful realloc shrink refunds delta after resize succeeds.
        reset_test_counters();
        assert_eq!(
            run_realloc(fake_old, layout, 64, &TEST_OPS, |_, _, _| fake_new),
            fake_new
        );
        assert_eq!(CHARGED.load(Ordering::Relaxed), 0);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 64);
        #[cfg(feature = "bench")]
        {
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 1);
            assert_eq!(HEAP_ALLOC.load(Ordering::Relaxed), 64);
            assert_eq!(EXACT_REALLOC_NEW.load(Ordering::Relaxed), 64);
        }

        // Dealloc refunds exact original size.
        reset_test_counters();
        run_dealloc(fake_old, layout, &TEST_OPS);
        assert_eq!(REFUNDED.load(Ordering::Relaxed), 128);
        #[cfg(feature = "bench")]
        {
            assert_eq!(EXACT_DEALLOC.load(Ordering::Relaxed), 128);
            assert_eq!(HEAP_FREE.load(Ordering::Relaxed), 1);
        }
    }

    /// Process entry enables continuous tracking before serving only for exact
    /// `TRACKING_ENV=1` (never missing/`""`/`"0"`/`"true"` even with snapshot
    /// enabled), keeping pre-window frees valid (`underflow_calls == 0`).
    #[cfg(feature = "bench")]
    #[test]
    fn startup_allocation_tracking_activates_before_first_window() {
        use wyrd_benchmark::allocation as alloc;

        let sn = "WYRD_METRICS_BENCHMARK_SNAPSHOT";
        for val in [None, Some(""), Some("0"), Some("true"), Some("1")] {
            let mut ran = false;
            temp_env::with_vars([(alloc::TRACKING_ENV, val), (sn, Some("1"))], || {
                let _ = super::run_process_entry(|| {
                    ran = true;
                    let pre = std::hint::black_box(vec![1_u8; 64 << 10]);
                    let s = alloc::status();
                    assert!(!s.window_open && s.tracking_enabled == (val == Some("1")));
                    if val == Some("1") {
                        assert!(s.live_bytes >= 64 << 10 && s.live_balance.is_valid());
                        alloc::open_window().expect("open");
                        drop(pre);
                        let w = alloc::close_window().expect("close");
                        assert!(w.start_live_bytes >= 64 << 10 && w.underflow_calls == 0);
                        assert!(w.live_bytes_valid && w.valid);
                        alloc::disable().expect("disable");
                    }
                });
            });
            assert!(ran);
        }
    }

    /// Verifies the production serve dispatch arm (`None` subcommand) installs
    /// the allocator purge hook before invoking the server runner.
    #[tokio::test]
    async fn serve_dispatch_installs_allocator_purge_hook() {
        wyrd_server::app::server::clear_allocator_purge_hook_for_test();
        assert!(!wyrd_server::app::server::has_registered_allocator_purge_hook());

        let mut saw_hook_before_run = false;
        let res = super::dispatch_command(None, None, |_mode, _committed| {
            saw_hook_before_run = wyrd_server::app::server::has_registered_allocator_purge_hook();
            async { Ok(()) }
        })
        .await;
        assert!(res.is_ok(), "serve dispatch must succeed");
        assert!(
            saw_hook_before_run,
            "serve dispatch must register allocator purge hook before invoking app::run"
        );
        wyrd_server::app::server::clear_allocator_purge_hook_for_test();
    }
}
