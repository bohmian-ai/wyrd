//! `dev-billing`: the loopback billing authority `mise run dev:full` always
//! runs, and the workspaces it sells to.
//!
//! `dev-billing serve <env-file>` serves [`BillingSimulator`] on
//! `127.0.0.1:8091`, writes the server's `WYRD_BILLING_*` settings to
//! `<env-file>` for the server to start with, and serves until stopped. Its
//! credentials are random for each run and nothing is ever charged.
//!
//! `dev-billing seed` prepares workspaces `free`, `individual` and `team`
//! beside the example's own tenant, on a running server and its fresh
//! database. Each has an administrator, one uploaded File nothing refers to,
//! one file a Card owns, and ingress accepted this month near or over its
//! allowance. Paid terms go through the ordinary subscription routes and the
//! simulator's own checkout.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Duration;

use reqwest::Method;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use uuid::Uuid;
use wyrd_client::WyrdClient;
use wyrd_client::cards::{ArtifactSpec, Cards};
use wyrd_client::config::ClientConfig;
use wyrd_client::platform::Platform;
use wyrd_client::storage::WyrdStorageClient;
use wyrd_client::transport::config::HttpConfig;
use wyrd_spec::DataTenantId;

use wyrd_spec::auth::{CreateTenantRequest, SecretBearer, Sha256Hex, TenantHumanAdmin};
use wyrd_spec::subscription::{
    StartSubscriptionRequest, StartSubscriptionResponse, SubscriptionStatus,
};
use wyrd_spec::tenant_policy::TenantResourcePolicyV1;
use wyrd_spec::verification::execution::{EvidenceFile, EvidencePlanRequest, EvidencePlanResponse};
use wyrd_sql::WyrdPostgres;
use wyrd_sql::dsn::ResolvedDsns;
use wyrd_sql::queries::tenant_policies::{
    ResourceWrite, put_usage_pricing, tenant_policy, write_resources,
};
use wyrd_testing::billing::{BillingSimulator, fixture_catalog};

/// Port the simulator serves on; `dev:full`'s server is configured before it starts.
const PORT: u16 = 8091;
/// Where the development server listens unless `WYRD_SERVER_URL` says otherwise,
/// as for `wyrd-server setup`.
const DEFAULT_SERVER: &str = "http://127.0.0.1:8080";
/// Every seeded administrator, as the development tenant's own.
const USERNAME: &str = "development";
/// Their password.
const PASSWORD: &str = "development-local";
/// The seeded workspaces: slug, display name, and ingress this month in GiB.
/// A slug naming a fixture plan subscribes to it.
const WORKSPACES: [(&str, &str, &str); 3] = [
    ("free", "Free example", "4.9"),
    ("individual", "Individual example", "30"),
    ("team", "Team example", "112.5"),
];
/// Longest a confirmed checkout may take to reach the workspace.
const CONFIRMATION: Duration = Duration::from_secs(30);

/// Every failure the binary reports before exiting 1.
type Failure = Box<dyn std::error::Error + Send + Sync>;

/// The development server's base URL.
fn server() -> String {
    std::env::var("WYRD_SERVER_URL").unwrap_or_else(|_| DEFAULT_SERVER.to_owned())
}

/// Write the server's settings for `simulator` to `path` as shell exports only
/// this user can read.
///
/// # Errors
/// Returns the failure when the file cannot be written.
fn write_env(simulator: &BillingSimulator, path: &Path) -> Result<(), Failure> {
    let config = simulator.server_config();
    let secret = |value: Option<SecretString>| value.map(|value| value.expose_secret().to_owned());
    let values = [
        ("WYRD_BILLING_AUTHORITY_ORIGIN", config.authority_origin),
        ("WYRD_BILLING_CHECKOUT_ORIGIN", config.checkout_origin),
        (
            "WYRD_BILLING_CATALOG_FILE",
            config.catalog_file.map(|file| file.display().to_string()),
        ),
        ("WYRD_BILLING_TOKEN", secret(config.token)),
        ("WYRD_BILLING_NOTICE_SECRET", secret(config.notice_secret)),
    ];
    let partial = path.with_extension("partial");
    // A leftover file would keep its own mode.
    if partial.exists() {
        std::fs::remove_file(&partial)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?;
    for (name, value) in values {
        let value = value.ok_or_else(|| format!("the simulator has no {name}"))?;
        writeln!(file, "export {name}='{value}'")?;
    }
    std::fs::rename(partial, path)?;
    Ok(())
}

/// Serve the simulator until stopped.
///
/// # Errors
/// Returns the failure when the port is taken or the settings cannot be written.
async fn serve(env_file: &Path) -> Result<(), Failure> {
    let simulator = BillingSimulator::start_on(PORT)?;
    simulator.send_notices_to(Some(&server()));
    write_env(&simulator, env_file)?;
    println!(
        "billing      local simulation at {}; no payment is ever taken",
        simulator.origin()
    );
    // Returning drops the simulator, which removes its catalog file.
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = stop.recv() => Ok(()),
        interrupted = tokio::signal::ctrl_c() => Ok(interrupted?),
    }
}

/// The development server as `credential`'s principal.
///
/// # Errors
/// Returns the client's configuration failure.
fn client(credential: SecretString) -> Result<WyrdClient, Failure> {
    Ok(WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: server(),
            ..HttpConfig::default()
        },
        credential: Some(credential),
        ..ClientConfig::default()
    })?)
}

/// Create, subscribe and fill every workspace.
///
/// # Errors
/// Returns the failure of any step.
async fn seed() -> Result<(), Failure> {
    let root = std::env::var("WYRD_PLATFORM_CREDENTIAL")
        .map_err(|_| "WYRD_PLATFORM_CREDENTIAL must hold the deployment's platform credential")?;
    let platform = Platform::connect_with(&client(root.into())?).await?;
    let postgres = WyrdPostgres::connect_from_dsns(&ResolvedDsns::from_env()?).await?;
    for (slug, display_name, ingress_gib) in WORKSPACES {
        let created = platform
            .create_tenant(&CreateTenantRequest {
                slug: slug.parse()?,
                display_name: display_name.to_owned(),
                human_admin: Some(TenantHumanAdmin {
                    username: USERNAME.to_owned(),
                    password: SecretBearer::new(PASSWORD.to_owned()),
                    email: None,
                }),
            })
            .await?;
        let admin = client(created.admin.credential.expose().to_owned().into())?;
        if fixture_catalog().plan(slug).is_some() {
            price(&postgres, created.tenant.id, slug).await?;
            subscribe(&admin, slug).await?;
        } else {
            limit_free(&postgres, created.tenant.id).await?;
        }
        store_files(&admin, slug).await?;
        let ingress = Command::new(std::env::current_exe()?.with_file_name("dev-seed"))
            .args(["--tenant", slug, "--ingress-gib", ingress_gib])
            .status()?;
        if !ingress.success() {
            return Err(format!("seeding ingress for {slug} failed").into());
        }
        println!(
            "billing      workspace {slug}: {ingress_gib} GiB accepted this month; sign in at /t/{slug}/login as {USERNAME} / {PASSWORD}"
        );
    }
    Ok(())
}

/// Give a workspace the free fixture's limits: 5 GiB of ingress a month, 1 GiB
/// of standalone storage and one member, all refused beyond.
///
/// # Errors
/// Returns the failure when the policy cannot be written.
async fn limit_free(postgres: &WyrdPostgres, tenant: DataTenantId) -> Result<(), Failure> {
    let limits: TenantResourcePolicyV1 = serde_json::from_value(json!({
        "bifrost_ingress": {
            "period": "calendar_month_utc", "bytes": 5_u64 << 30, "on_exhaustion": "reject"
        },
        "object_storage": { "bytes": 1_u64 << 30, "on_exhaustion": "reject" },
        "member_limit": 1,
    }))?;
    let operator = postgres.operator_pool().ok_or("no operator login")?;
    let mut conn = operator.begin_platform_audited().await?;
    let current = tenant_policy(&mut conn, tenant)
        .await?
        .ok_or("the workspace has no policy")?;
    write_resources(
        &mut conn,
        tenant,
        current.revision,
        ResourceWrite::Plan(&limits),
    )
    .await?
    .ok_or("the workspace's policy changed meanwhile")?;
    conn.commit().await?;
    Ok(())
}

/// Price `tenant`'s usage as plan `name` from the start of this UTC month, so
/// its report estimates charges; production pricing starts a month later.
///
/// # Errors
/// Returns the failure when the pricing cannot be written.
async fn price(postgres: &WyrdPostgres, tenant: DataTenantId, name: &str) -> Result<(), Failure> {
    let catalog = fixture_catalog();
    let plan = catalog.plan(name).ok_or("unknown plan")?;
    let pricing = serde_json::from_value(json!({ "schema_version": "1", "spec": plan.pricing }))?;
    let operator = postgres.operator_pool().ok_or("no operator login")?;
    let mut conn = operator.begin_platform_audited().await?;
    put_usage_pricing(&mut conn, tenant, &pricing).await?;
    sqlx::query(
        "UPDATE wyrd.usage_pricing_revisions \
            SET effective_from = date_trunc('month', statement_timestamp() AT TIME ZONE 'UTC') \
                AT TIME ZONE 'UTC' \
          WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .execute(&mut **conn.transaction())
    .await?;
    conn.commit().await?;
    Ok(())
}

/// Buy the plan called `slug` for the workspace of the same name, confirming
/// the simulator's checkout as a browser would.
///
/// # Errors
/// Returns the failure of a request, or when the confirmed term does not
/// appear within [`CONFIRMATION`].
async fn subscribe(admin: &WyrdClient, slug: &str) -> Result<(), Failure> {
    let path = format!("/v1/tenants/{slug}/tenant/subscription");
    let status: SubscriptionStatus = admin.request_json(Method::GET, &path, None::<&()>).await?;
    let started: StartSubscriptionResponse = admin
        .request_json(
            Method::POST,
            &path,
            Some(&StartSubscriptionRequest {
                request_id: Uuid::new_v4(),
                plan: slug.to_owned(),
                catalog_revision: status.catalog_revision,
                expected_revision: status.policy_revision,
            }),
        )
        .await?;
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .post(format!("{}/settle", started.checkout_url))
        .form(&[("outcome", "confirm")])
        .send()
        .await?
        .error_for_status()?;
    tokio::time::timeout(CONFIRMATION, async {
        loop {
            let status: SubscriptionStatus =
                admin.request_json(Method::GET, &path, None::<&()>).await?;
            if status.term.is_some() {
                return Ok::<(), Failure>(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .map_err(|_| format!("the {slug} subscription was not confirmed"))?
}

/// Store one File nothing refers to and one Artifact Card with a file of its own.
///
/// # Errors
/// Returns the failure of an upload.
async fn store_files(admin: &WyrdClient, slug: &str) -> Result<(), Failure> {
    let content = format!("An uploaded file of the {slug} example that no Card owns.\n")
        .repeat(1024)
        .into_bytes();
    let planned: EvidencePlanResponse = admin
        .request_json(
            Method::POST,
            &format!("/v1/tenants/{slug}/verification/evidence"),
            Some(&EvidencePlanRequest {
                files: vec![EvidenceFile {
                    sha256: Sha256Hex::digest(&content),
                    size_bytes: u64::try_from(content.len())?,
                }],
            }),
        )
        .await?;
    let storage = WyrdStorageClient::new(admin);
    for file in &planned.uploads {
        storage
            .upload_artifact(
                &file.upload_id,
                &file.plan,
                content.clone(),
                &file.upload_id.to_string(),
            )
            .await?;
    }
    let source = tempfile::tempdir()?;
    std::fs::write(
        source.path().join("handbook.md"),
        "# Handbook\n\nThis file belongs to a Card.\n",
    )?;
    Cards::connect_with(admin)
        .await?
        .upload_artifact(
            source.path(),
            serde_json::from_value(json!({ "name": "handbook", "version": "1.0.0" }))?,
            ArtifactSpec {
                artifact_kind: "file".to_owned(),
                ..ArtifactSpec::default()
            },
        )
        .await?;
    Ok(())
}

/// Run the named mode on the shared Wyrd runtime the simulator serves on.
fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let outcome = wyrd_runtime::runtime().block_on(async {
        match arguments.as_slice() {
            ["serve", env_file] => serve(Path::new(env_file)).await,
            ["seed"] => seed().await,
            _ => Err("usage: dev-billing serve <env-file> | seed".into()),
        }
    });
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("billing      FAILED: {error}");
            ExitCode::FAILURE
        }
    }
}
