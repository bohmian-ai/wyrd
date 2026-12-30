//! Embedded SPA browser journey host and single Vitest launcher.
//!
//! Owns [`run_ui_vitest`], the single crate-visible Vitest invocation owner
//! shared across browser journey tests, together with real-server fixtures for
//! Account (`board_ui_journey`), onboarding (`onboarding_ui_journey`),
//! the platform console (`platform_ui_journey`),
//! multi-replica SSO (`production_ui_journey`), direct container identity
//! (`production_ui_container_journey`), and the Settings usage report
//! (`usage_ui_journey`). Zero Node BFF or bundled NGINX is started.

use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use wyrd_auth_oidc::{ClientAuth, IssuerConfigResolver as _, TrustedIssuer};
use wyrd_kms::{SecretContext, SecretPurpose, SecretScope};
use wyrd_server_verification::operators::ProviderEndpoints;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::AccountingPeriod;
use wyrd_spec::subscription::DelinquencyStage;
use wyrd_sql::queries::gateway::gateway_credential_secret;
use wyrd_sql::queries::operator_connections::{get_connection, list_connections};
use wyrd_testing::billing::BillingSimulator;
use wyrd_testing::human_login::{post_password_login, tenant_session_cookie};
use wyrd_testing::{WyrdTestServer, WyrdTestServerBuilder, provider_sign_in};

use crate::platform_admin_e2e::tenant_policy::subscription::cycles::billed_workspace;
use crate::platform_admin_e2e::tenant_policy::subscription::nonpayment::unpaid_workspace;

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
/// Tenant whose Active Keycloak connection is replaced by the second realm.
const REPLACEMENT_TENANT: &str = "ui-replacement";
/// Tenant holding a secret with every owner, changed only by [`SECRETS_CASE`].
const SECRETS_TENANT: &str = "board-secrets";
/// The Chromium case whose changes [`SecretsWorkspace::verify`] checks at rest.
const SECRETS_CASE: &str =
    "Each owner replaces or renews its own stored secret and keeps its settings";
/// The Chromium case whose sends [`verify_notifications`] checks at the provider.
const NOTIFICATIONS_CASE: &str =
    "Notifications manages destinations and tests exactly the target it names";
/// The Chromium case whose exact-grant sends [`verify_notifications`] checks.
const NOTIFICATION_GRANTS_CASE: &str =
    "Notifications tests need exactly their own grants, with or without reading destinations";
/// The Chromium case whose retries `BoardDeliveries::verify_retry` checks.
const DELIVERY_RETRY_CASE: &str =
    "Deliveries retry the target they froze and stop at a disabled destination";
/// The password of each board/account tenant's local User, `<service>-human`.
const BOARD_HUMAN_PASSWORD: &str = "board journey human password";
/// The password of the usage workspace's local Users.
const USAGE_PASSWORD: &str = "usage journey human password 2026";
/// The client-address header trusted ingress supplies.
const CLIENT_ADDRESS_HEADER: &str = "x-real-ip";

/// Provider-independent Account and 003B Board-transfer cases run by `test:board:ui`.
const ACCOUNT_CORE_CASES: &[&str] = &[
    "Workspace shell keeps navigation, modal focus cycle, desktop-resize close, and content within the viewport",
    "Account cold load overlaps session and route module, proves real cursor continuation, warm reuse, zero-read shell, and live negative controls",
    "Account personal API key lifecycle enforces bounds, scopes, authoritative metadata, secret cleanup, and durable revocation",
    "Password change distinguishes wrong current password from expiry, then rotates password and revokes sibling sessions",
    "Entry availability exhausts retries before manual Retry, preserves mounted draft on non-placeholder chunk failure, and allows explicit Reload",
    "Delayed identity transitions cancel real server reads, preserve source tabs, recover Back retry, and evict only refused resource",
    "Visual & responsive check covers all six assigned studies at 1280, 1440, and 390 in both themes",
    "Invitations and direct admin reset codes enforce acceptance, revocation, single use, and no auto-login",
    "Account pages 51 active personal credentials across the 50-row boundary without rediscovery or unrelated counts",
    "Rust deep link, ambiguous cookies, foreign origin mutation, workspace switch, and sign-out enforce embedded host isolation",
    "Data expiration sets and clears one table rule with one request each and rereads nothing",
    "Secrets adds, replaces, renews and revokes a provider key without ever showing its value",
    NOTIFICATIONS_CASE,
    NOTIFICATION_GRANTS_CASE,
    "Notifications reads one page however many destinations it holds",
    "Settings security studies hold at 1280, 1440, and 390 in both themes",
    "A viewer reads People on the next request after an administrator grants a scoped role",
    "Service accounts are created with or without one scoped role and refresh their counts once",
    "Role pickers reach roles past the first page of 50",
    "Access studies hold at 1280, 1440, and 390 in both themes",
];

/// Provider-dependent Account cases run under `test:identity:ui`.
const ACCOUNT_PROVIDER_CASES: &[&str] = &[
    "Mail-backed verified signup, browser-bound discovery, recovery email, and mailed password reset work end-to-end",
    "Provider login verifies advertised order, mandatory SSO, real completion redirect, and sibling broadcast",
    "Settings security reads fail, retry and recover one at a time",
    SECRETS_CASE,
];

/// Opens each member's admitting review.
const REVIEW_LINKS_CASE: &str = "Reviews open from Verify and an execution at the admitting set";

/// Denies those same reviews to a reader outside their Repository.
const REVIEW_DENIAL_CASE: &str = "Reviews deny a Repository outside the reader's scope";

/// Adds a third review, which the review server's runtime runs.
const REVIEW_ADDING_CASE: &str = "Reviews follow a newer review under another policy version";

/// The model calls of that review: one for each Verifier its policy binds.
const ADDED_REVIEW_CALLS: usize = 3;

/// Counts what Verify's browser traffic costs on published lifecycles.
const VERIFY_BUDGET_CASE: &str = "Verify budgets independent support and probe sensitivity";

/// Follows one reader's published executions from Verify to a file.
const VERIFY_QUERY_CASE: &str = "Verify carries one authorized selection through Query to CSV";

/// Embedded SPA investigation workbench cases (`tests/board.integration.test.ts`).
const BOARD_INVESTIGATION_CASES: &[&str] = &[
    "Execution snapshot preserves recorded member identity",
    "Execution projection restores authored evidence and findings",
    "Execution publication selects exact producers and downloads",
    "Execution recovery distinguishes unknown and terminal outcomes",
    "Workbench target isolation and refusal",
    "Workbench definition and chart round trip",
    "Workbench obsolete completion and conflict",
    "Dashboard immutable pinned and latest revisions",
    "Dashboard layout equivalence and navigation",
    "Dashboard resize and range execution",
    "Home independent sections and selection recovery",
    "Sharing exclusive targets and reauthorization",
    "Investigation validated routes and calendar precision",
    "Investigation candidate cancellation and refusal",
    "Investigation Live hold and brush",
    "Facets independent cache and continuation",
    "Facets autocomplete and off-page selections",
    "Verify population authorization and restoration",
    "Logs selected detail and history",
    "Trace origin and exact correlated logs",
    "Trace tied pagination and malformed hierarchy",
    "RUM retained continuation and page labels",
    "Overview filtered analytical quantities",
    "Overview independent service and failure sections",
    "Metric values identity grouping and overflow",
    "Metric values discovery selection and reset",
    "Charts authored series gaps and brushing",
    "Metrics lifecycle successful late body completion",
    "Metrics lifecycle confirmed transport cancellation",
    "Metrics lifecycle Account workspace replacement",
    "Metrics lifecycle same-user relogin",
    "Metrics lifecycle cross-tab logout and Back",
    "Investigation transport retries and cancellation",
    VERIFY_BUDGET_CASE,
    VERIFY_QUERY_CASE,
    "Getting started published files and return",
    "Getting started holds the approved study and works by keyboard",
    "Registry exact Card links and version bindings",
    "Registry edits one binding and keeps its sibling and prior version",
    "Registry file previews and downloads",
    "Registry Service charts and scoped Verify",
    "Gateway overview frozen window and independent sections",
    "Gateway controls independent drafts and principal budgets",
    "Gateway controls two waves, exact amounts and newer edits",
    "Gateway capture records exactly the chosen content of later calls",
    "Gateway pages at every width and theme",
    "Gateway deployments and negotiated prices",
    "Repositories connect through GitHub to a declared Card",
    "Reviews page the latest and a pinned set of Verifiers",
    "Reviews open a pinned report and return to the latest",
    "Reviews keep completed reports, feedback and Verify in agreement",
    REVIEW_LINKS_CASE,
    REVIEW_DENIAL_CASE,
    REVIEW_ADDING_CASE,
    "Deliveries page outcomes, keep tests apart and hide unreadable rows",
    DELIVERY_RETRY_CASE,
    "Settings Overview matches the pages that own its figures",
    "Settings Overview reads once and refuses each section alone",
];

/// Active Vitest integration suites under `wyrd-ui/tests/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActiveUiSuite {
    /// Embedded Account, shell, and entry journeys (`tests/account.integration.test.ts`).
    Account,
    /// Embedded investigation workbench journeys (`tests/board.integration.test.ts`).
    Board,
    /// Recorded Run journeys (`tests/experiment.integration.test.ts`).
    Experiment,
    /// Mailpit and Google/Turnstile onboarding journeys (`tests/onboarding.integration.test.ts`).
    Onboarding,
    /// Platform console journeys (`tests/platform.integration.test.ts`).
    Platform,
    /// Multi-replica Rust SSO and credential journeys (`tests/production-auth.integration.test.ts`).
    ProductionAuth,
    /// Settings usage report journeys (`tests/usage.integration.test.ts`).
    Usage,
}

impl ActiveUiSuite {
    /// Repository-relative test file path inside `wyrd-ui/`.
    pub(crate) const fn file(self) -> &'static str {
        match self {
            Self::Account => "tests/account.integration.test.ts",
            Self::Board => "tests/board.integration.test.ts",
            Self::Experiment => "tests/experiment.integration.test.ts",
            Self::Onboarding => "tests/onboarding.integration.test.ts",
            Self::Platform => "tests/platform.integration.test.ts",
            Self::ProductionAuth => "tests/production-auth.integration.test.ts",
            Self::Usage => "tests/usage.integration.test.ts",
        }
    }

    /// Environment variable carrying the serialized fixture JSON for this suite.
    pub(crate) const fn fixture_env(self) -> &'static str {
        match self {
            Self::Account | Self::Board => "WYRD_UI_BOARD",
            Self::Experiment => "WYRD_UI_EXPERIMENT",
            Self::Onboarding => "WYRD_UI_ONBOARDING",
            Self::Platform => "WYRD_UI_PLATFORM",
            Self::ProductionAuth => "WYRD_UI_JOURNEY",
            Self::Usage => "WYRD_UI_USAGE",
        }
    }
}

/// Selected subset of `board_ui_journey`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoardSuiteSelection {
    /// Provider-independent Account and 003B Board-transfer cases.
    Core,
    /// Mailpit + Keycloak + Dex provider-dependent Account cases.
    Providers,
    /// All Account cases (requires Mailpit + Keycloak + Dex).
    Full,
}

/// Parse `WYRD_UI_BOARD_SUITE` and reject unknown or retired suite names.
fn parse_board_suite(raw: Option<&str>) -> Result<BoardSuiteSelection, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(BoardSuiteSelection::Core),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "account" | "core" => Ok(BoardSuiteSelection::Core),
            "providers" => Ok(BoardSuiteSelection::Providers),
            "full" => Ok(BoardSuiteSelection::Full),
            other => Err(format!(
                "unknown WYRD_UI_BOARD_SUITE={other:?}; expected one of 'account', 'providers', or 'full'"
            )),
        },
    }
}

/// Mailpit and OIDC issuer endpoints required for provider-dependent suites.
#[derive(Debug)]
struct ProviderEnv {
    /// Mailpit `(smtp, api)` endpoints.
    mailpit: (String, String),
    /// OIDC `(keycloak, dex)` issuer URLs.
    oidc: (String, String),
}

/// Require Mailpit and OIDC provider environment variables for provider suites.
fn require_provider_env(
    smtp: Option<String>,
    api: Option<String>,
    keycloak: Option<String>,
    dex: Option<String>,
) -> Result<ProviderEnv, String> {
    let smtp = smtp.filter(|s| !s.is_empty()).ok_or_else(|| {
        "WYRD_TEST_MAILPIT_SMTP is required for provider Account suite".to_owned()
    })?;
    let api = api
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "WYRD_TEST_MAILPIT_API is required for provider Account suite".to_owned())?;
    let keycloak = keycloak
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "WYRD_KEYCLOAK_ISSUER is required for provider Account suite".to_owned())?;
    let dex = dex
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "WYRD_DEX_ISSUER is required for provider Account suite".to_owned())?;
    Ok(ProviderEnv {
        mailpit: (smtp, api),
        oidc: (keycloak, dex),
    })
}

/// Parsed summary of a Vitest JSON report.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UiVitestOutcome {
    /// Passed test case titles in execution order.
    pub(crate) passed: Vec<String>,
    /// Failed test case titles.
    pub(crate) failed: Vec<String>,
    /// Skipped/pending/todo test case titles.
    pub(crate) skipped: Vec<String>,
}

/// Invocation parameters for [`run_ui_vitest`].
pub(crate) struct UiVitestRequest<'a> {
    /// Active test suite under `wyrd-ui/tests/`.
    pub(crate) suite: ActiveUiSuite,
    /// Bound Rust server origin(s) whose embedded SPA entry and script must load.
    pub(crate) verify_origins: &'a [&'a str],
    /// Fixture payload passed via `suite.fixture_env()`.
    pub(crate) fixture: Value,
    /// Optional Vitest `-t` regex filter.
    pub(crate) filter: Option<&'a str>,
    /// Exact test titles that must pass when `filter` is not narrowing further.
    pub(crate) required_cases: &'a [&'a str],
}

/// An unused loopback port.
///
/// # Panics
/// Panics when no port can be bound.
pub(crate) fn free_port() -> u16 {
    free_addr().port()
}

/// An unused loopback address.
///
/// # Panics
/// Panics when no port can be bound.
pub(crate) fn free_addr() -> std::net::SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .expect("loopback port binds")
        .local_addr()
        .expect("bound port has an address")
}

/// The UI directory.
fn ui_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../wyrd-server/wyrd-ui")
}

/// Active production-auth Chromium cases in `tests/production-auth.integration.test.ts`.
const PRODUCTION_AUTH_CASES: &[&str] = &[
    "production SSO crosses replicas",
    "OIDC-off credential UI",
    "production multi-provider tenant switch",
    "production SSO account settings",
    "production provider replacement settings",
    "production required company SSO settings",
    "A failed policy reread holds back ending company sign-in until it recovers",
];

/// Active platform console Chromium cases in `tests/platform.integration.test.ts`.
const PLATFORM_CASES: &[&str] = &[
    "a platform operator signs in to the console and navigates it by route data",
    "a password administrator confirms the pending change or keeps the draft",
    "a platform SSO administrator confirms only as themselves and only while the change is pending",
    "a platform session that ended hides the console, whatever finds out",
    "Back restores a live platform console and never one whose session ended elsewhere",
    "a platform read that keeps failing offers a retry",
    "an operator hands over, replaces, mails and resends a first administrator's invitation",
    "platform directories page, filter and administer from one bounded read",
    "a platform operator raises a workspace's limit without resetting its use",
    "a shared provider is offered only after its exact revision is tested and turned on",
    "configured telemetry: a replica change and Back reload metrics alone; a range change reloads the view",
    "unconfigured telemetry: the page says so and reads nothing more",
    "a refused telemetry status reads nothing further until access returns",
    "a visible page refreshes metrics alone, never twice at once and never while hidden",
    "an operational trace opens and returns with no customer data in any answer or view",
    "platform pages fit the approved studies in both themes and at every width",
];

/// Active onboarding Chromium cases in `tests/onboarding.integration.test.ts`.
const ONBOARDING_CASES: &[&str] = &[
    "the root page offers creation and discovery only when they are usable",
    "an emailed proof creates a workspace whose administrator signs in with a passphrase",
    "at the owned-workspace limit the page replaces creation with the way back",
    "a verified address finds its workspaces by link or pasted code",
    "a password account resets its password with a mailed code",
    "a signed-in administrator verifies a recovery email from the account page",
    "a signed-out browser opening a recovery email link is told to sign in",
    "the administrator invites a teammate who enrolls and approves a CLI sign-in",
    "a Google proof creates a workspace its creator signs in to with Google",
    "a Google proof without a verified email confirms one by mail and creates the same attempt",
    "a configured challenge refuses a failed token, and the fresh token creates one workspace",
];

/// Active usage Chromium cases that read a working deployment.
const USAGE_AVAILABLE_CASES: &[&str] = &[
    "available: a usage-only member reads, switches and exports exact usage for each month",
    "available: a viewer without usage:read sees a refusal, never zero",
    "available: bytes past 2^53 stay exact in the totals, the table and the export",
    "available: an administrator of a deployment that sells nothing is offered nothing",
];

/// Active usage Chromium cases that free storage before it is measured again.
const USAGE_CLEANUP_CASES: &[&str] = &[
    "cleanup: a confirmed and an interrupted deletion free Files while capacity waits to be measured",
    "cleanup: a usage-only member is refused the listing",
];

/// Active usage Chromium cases that follow the freed storage's measurement.
const USAGE_MEASURED_CASES: &[&str] =
    &["measured: capacity falls by the deleted Files once measured, and nothing is pending"];

/// Active usage Chromium cases that read a deployment selling the fixture plans.
const USAGE_HOSTED_CASES: &[&str] = &[
    "hosted: an administrator buys, upgrades and cancels a plan through the simulated checkout",
    "hosted: a renewed workspace over its seats sees what it paid, what it owes and what to do",
    "hosted: a change another administrator started is shown without its payment",
];

/// The usage-suite Chromium case that schedules a deletion and undoes it.
const DELETION_CASES: &[&str] =
    &["deleting: an administrator verifies, schedules and undoes a workspace's deletion"];

/// The usage-suite Chromium case that finds a deletion's recovery over.
const DELETION_ENDED_CASES: &[&str] =
    &["ended: nobody restores a workspace whose recovery is over"];

/// Active usage Chromium cases over one unpaid renewal, each at its own stage.
const USAGE_RECOVERY_CASES: &[&str] = &[
    "recovery due: a failed renewal says what is owed by when, and an unavailable portal changes nothing",
    "recovery restricted: coming back from the portal proves nothing and a confirmed payment restores access",
    "recovery closed: an administrator still reads usage and can only start a new subscription",
    "recovery review: an ended recovery offers nothing and says nothing was erased",
];

/// The platform operator's view of that workspace once it awaits review.
const USAGE_REFERRAL_CASES: &[&str] =
    &["recovery referral: the operator sees which workspace awaits review and since when"];

/// Active usage Chromium cases that read a deployment without accounting.
const USAGE_UNAVAILABLE_CASES: &[&str] =
    &["unavailable: unreadable accounting is a problem, never zero"];

/// Every case of the Identity family, which one `WYRD_UI_FILTER` selects from.
fn identity_family() -> Vec<&'static str> {
    [
        PRODUCTION_AUTH_CASES,
        ONBOARDING_CASES,
        PLATFORM_CASES,
        ACCOUNT_PROVIDER_CASES,
        USAGE_AVAILABLE_CASES,
        USAGE_CLEANUP_CASES,
        USAGE_MEASURED_CASES,
        USAGE_UNAVAILABLE_CASES,
        USAGE_HOSTED_CASES,
        DELETION_CASES,
        DELETION_ENDED_CASES,
        USAGE_RECOVERY_CASES,
        USAGE_REFERRAL_CASES,
    ]
    .concat()
}

/// Resolve a family-scoped regex `filter` against the full `family_cases`
/// inventory and return the exact subset of `suite_cases` that must pass in
/// this file.
///
/// - When `filter` is `None`, every case in `suite_cases` is required.
/// - When `filter` is `Some`, rejects invalid regexes and patterns matching 0
///   cases across `family_cases`.
/// - When the pattern matches cases only in another file of the same family,
///   returns `Ok(Vec::new())` so the caller skips launching Vitest for this
///   unrelated file cleanly instead of failing.
fn resolve_family_selection<'a>(
    family_cases: &[&'a str],
    suite_cases: &[&'a str],
    filter: Option<&str>,
) -> Result<Vec<&'a str>, String> {
    let Some(pattern) = filter else {
        return Ok(suite_cases.to_vec());
    };
    let regex = regex::Regex::new(pattern)
        .map_err(|err| format!("invalid UI case filter regex {pattern:?}: {err}"))?;
    let family_matches = family_cases
        .iter()
        .filter(|name| regex.is_match(name))
        .count();
    if family_matches == 0 {
        return Err(format!(
            "UI case filter {pattern:?} matched 0 active cases in family (candidates={family_cases:?})"
        ));
    }
    Ok(suite_cases
        .iter()
        .copied()
        .filter(|name| regex.is_match(name))
        .collect())
}

/// Build a `reqwest::Client` that trusts `SSL_CERT_FILE` when set for native
/// TLS container journeys.
fn journey_http_client(follow_redirects: bool) -> reqwest::Client {
    let mut builder = reqwest::Client::builder();
    if !follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if let Ok(path) = std::env::var("SSL_CERT_FILE")
        && !path.is_empty()
    {
        let pem = std::fs::read(&path)
            .unwrap_or_else(|err| panic!("failed to read SSL_CERT_FILE {path}: {err}"));
        let cert = reqwest::Certificate::from_pem(&pem)
            .unwrap_or_else(|err| panic!("failed to parse SSL_CERT_FILE {path}: {err}"));
        builder = builder.add_root_certificate(cert);
    }
    builder.build().expect("journey HTTP client builds")
}

/// Verify that `origin` serves the embedded SPA HTML document (`200 OK`,
/// `text/html`) and its referenced hashed JavaScript asset (`200 OK`,
/// JavaScript content type, non-empty bytes).
///
/// # Errors
/// Returns a diagnostic if the SPA is not embedded (`503`), returns a non-HTML
/// body, omits a hashed `/assets/*.js` script, or fails to serve that script.
pub(crate) async fn verify_embedded_spa_entry(origin: &str) -> Result<String, String> {
    let client = journey_http_client(true);
    let doc = client
        .get(format!("{origin}/"))
        .send()
        .await
        .map_err(|err| format!("failed to fetch embedded SPA entry at {origin}/: {err}"))?;
    if doc.status() != reqwest::StatusCode::OK {
        return Err(format!(
            "embedded SPA entry at {origin}/ returned {} (compile with WYRD_REQUIRE_SPA=1 after `mise run ui:build:spa`)",
            doc.status()
        ));
    }
    let doc_ct = doc
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !doc_ct.starts_with("text/html") {
        return Err(format!(
            "embedded SPA entry at {origin}/ returned non-HTML content-type {doc_ct:?}"
        ));
    }
    let html = doc
        .text()
        .await
        .map_err(|err| format!("failed reading SPA HTML at {origin}/: {err}"))?;
    let script = wyrd_server::http::spa::extract_spa_script(&html).ok_or_else(|| {
        format!("embedded SPA HTML at {origin}/ referenced no /assets/*.js script")
    })?;
    let asset = client
        .get(format!("{origin}{script}"))
        .send()
        .await
        .map_err(|err| format!("failed to fetch embedded SPA script {origin}{script}: {err}"))?;
    if asset.status() != reqwest::StatusCode::OK {
        return Err(format!(
            "embedded SPA script {origin}{script} returned {}",
            asset.status()
        ));
    }
    let asset_ct = asset
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !asset_ct.contains("javascript") {
        return Err(format!(
            "embedded SPA script {origin}{script} returned non-JS content-type {asset_ct:?}"
        ));
    }
    let bytes = asset
        .bytes()
        .await
        .map_err(|err| format!("failed reading SPA script {origin}{script}: {err}"))?;
    if bytes.is_empty() {
        return Err(format!("embedded SPA script {origin}{script} was empty"));
    }
    Ok(script)
}

/// Validate a parsed Vitest JSON report against execution success, zero-test,
/// skipped-test, and required-case invariants.
fn verify_vitest_report(
    report: &Value,
    exit_ok: bool,
    suite_file: &str,
    required_cases: &[&str],
) -> Result<UiVitestOutcome, String> {
    let mut passed = Vec::new();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    let results = report["testResults"]
        .as_array()
        .ok_or_else(|| format!("{suite_file}: Vitest JSON report missing testResults array"))?;
    for file_result in results {
        let assertions = file_result["assertionResults"]
            .as_array()
            .ok_or_else(|| format!("{suite_file}: Vitest report missing assertionResults"))?;
        for assertion in assertions {
            let title = assertion["title"]
                .as_str()
                .unwrap_or("<unnamed>")
                .to_owned();
            match assertion["status"].as_str().unwrap_or("unknown") {
                "passed" => passed.push(title),
                "failed" => failed.push(title),
                "skipped" | "pending" | "todo" => skipped.push(title),
                other => failed.push(format!("{title} (status={other})")),
            }
        }
    }

    if !failed.is_empty() {
        return Err(format!(
            "{suite_file}: {} test(s) failed: {:?}",
            failed.len(),
            failed
        ));
    }
    if passed.is_empty() {
        return Err(format!(
            "{suite_file}: selected 0 passed tests (skipped={skipped:?}); refusing empty or unmatched selection"
        ));
    }
    if !required_cases.is_empty() {
        let passed_set: BTreeSet<&str> = passed.iter().map(String::as_str).collect();
        let missing: Vec<&str> = required_cases
            .iter()
            .copied()
            .filter(|name| !passed_set.contains(name))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "{suite_file}: missing required case(s): {missing:?} (passed={passed:?}, skipped={skipped:?})"
            ));
        }
    }
    if !exit_ok {
        return Err(format!(
            "{suite_file}: Vitest exited with failure (passed={}, failed={}, skipped={})",
            passed.len(),
            failed.len(),
            skipped.len()
        ));
    }
    Ok(UiVitestOutcome {
        passed,
        failed,
        skipped,
    })
}

/// Escape literal test names into an exact alternation regex for Vitest `-t`.
fn exact_case_filter(cases: &[&str]) -> String {
    let mut parts = Vec::with_capacity(cases.len());
    for case in cases {
        let mut escaped = String::with_capacity(case.len() + 8);
        escaped.push('^');
        for ch in case.chars() {
            if matches!(
                ch,
                '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
            ) {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
        escaped.push('$');
        parts.push(escaped);
    }
    parts.join("|")
}

/// Single crate-visible Vitest invocation owner for all active browser suites.
///
/// Verifies embedded SPA HTML and hashed script delivery on every supplied
/// bound origin before launching `pnpm exec vitest run` against the exact file
/// under `wyrd-ui/tests/`, captures machine-readable per-case JSON results,
/// and rejects nonzero exits, zero-test selections, skipped-only runs, and
/// missing required cases.
///
/// # Errors
/// Returns a diagnostic describing any failed embedded-asset preflight,
/// Vitest execution failure, empty selection, or missing required case.
pub(crate) async fn run_ui_vitest(request: UiVitestRequest<'_>) -> Result<UiVitestOutcome, String> {
    assert!(
        !request.verify_origins.is_empty(),
        "run_ui_vitest requires at least one bound origin to verify embedded SPA entry"
    );
    for origin in request.verify_origins {
        verify_embedded_spa_entry(origin).await?;
    }

    let ui = ui_dir();
    let suite_file = request.suite.file();
    if !ui.join(suite_file).is_file() {
        return Err(format!("active UI suite file is missing: {suite_file}"));
    }

    let report_dir = tempfile::tempdir().map_err(|err| format!("tempdir failed: {err}"))?;
    let report_path = report_dir.path().join("vitest-report.json");
    let report_arg = report_path.to_string_lossy().into_owned();
    let fixture_env = request.suite.fixture_env();
    let fixture_json = request.fixture.to_string();
    let filter_owned = request.filter.map(ToOwned::to_owned);

    let status = tokio::task::spawn_blocking(move || {
        let mut vitest = Command::new("pnpm");
        vitest
            .current_dir(&ui)
            .args([
                "exec",
                "vitest",
                "run",
                suite_file,
                "--reporter=verbose",
                "--reporter=json",
                &format!("--outputFile={report_arg}"),
            ])
            .env("WYRD_UI_INTEGRATION", "1")
            .env(fixture_env, fixture_json);
        if let Some(pattern) = filter_owned.as_deref() {
            vitest.args(["-t", pattern]);
        }
        vitest.status()
    })
    .await
    .map_err(|err| format!("vitest join error: {err}"))?
    .map_err(|err| format!("failed spawning pnpm vitest: {err}"))?;

    let raw_report = std::fs::read_to_string(&report_path).map_err(|err| {
        format!("{suite_file}: Vitest exited {status} without writing JSON report: {err}")
    })?;
    let report: Value = serde_json::from_str(&raw_report)
        .map_err(|err| format!("{suite_file}: invalid Vitest JSON report: {err}"))?;
    let outcome = verify_vitest_report(
        &report,
        status.success(),
        suite_file,
        request.required_cases,
    )?;
    eprintln!(
        "[ui-vitest] {suite_file}: {} passed ({:?})",
        outcome.passed.len(),
        outcome.passed
    );
    Ok(outcome)
}

/// Verify direct Rust trusted-ingress and untrusted spoofed-header behavior:
///
/// 1. A replica trusting loopback `X-Real-IP` attributes each visitor's
///    failed password login to its own `X-Real-IP` source window while ignoring
///    browser-spoofed `X-Forwarded-For`.
/// 2. A default replica without trusted ingress ignores spoofed `X-Real-IP`
///    and `X-Forwarded-For` headers and records under the real peer loopback
///    address instead.
///
/// # Panics
/// Panics when replica setup fails or stored source windows diverge.
async fn direct_rust_trusted_ingress_preserves_sources(srv: &WyrdTestServer, origin: &str) {
    let trusted = Box::pin(
        srv.start_bound_replica(
            WyrdTestServerBuilder::default()
                .with_public_url_for_test(origin)
                .with_trusted_ingress_for_test(&["127.0.0.1/32", "::1/128"], CLIENT_ADDRESS_HEADER),
        ),
    )
    .await
    .expect("trusted-ingress replica starts");
    let untrusted = Box::pin(
        srv.start_bound_replica(WyrdTestServerBuilder::default().with_public_url_for_test(origin)),
    )
    .await
    .expect("untrusted replica starts");

    let trusted_url = trusted.base_url().expect("trusted URL");
    let untrusted_url = untrusted.base_url().expect("untrusted URL");
    let tenant = srv.pg_fixture().tenant_slug().to_owned();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client builds");

    for visitor in ["198.51.100.31", "198.51.100.32"] {
        let resp = client
            .post(format!("{trusted_url}/auth/browser/password/login"))
            .header("origin", origin)
            .header(CLIENT_ADDRESS_HEADER, visitor)
            .header("x-forwarded-for", "203.0.113.9")
            .json(
                &json!({ "tenant": tenant, "username": "nobody", "password": "not-the-password" }),
            )
            .send()
            .await
            .expect("trusted replica answers");
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    let spoofed = client
        .post(format!("{untrusted_url}/auth/browser/password/login"))
        .header("origin", origin)
        .header(CLIENT_ADDRESS_HEADER, "198.51.100.99")
        .header("x-forwarded-for", "203.0.113.9")
        .json(&json!({ "tenant": tenant, "username": "nobody", "password": "not-the-password" }))
        .send()
        .await
        .expect("untrusted replica answers");
    assert_eq!(spoofed.status(), reqwest::StatusCode::UNAUTHORIZED);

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
    assert!(
        windows.contains(&("198.51.100.31".to_owned(), 1)),
        "missing trusted visitor 1: {windows:?}"
    );
    assert!(
        windows.contains(&("198.51.100.32".to_owned(), 1)),
        "missing trusted visitor 2: {windows:?}"
    );
    assert!(
        !windows
            .iter()
            .any(|(s, _)| s == "203.0.113.9" || s == "198.51.100.99"),
        "spoofed headers must never create source windows: {windows:?}"
    );
    assert!(
        windows.iter().any(|(s, _)| s == "127.0.0.1" || s == "::1"),
        "untrusted replica must record real loopback peer: {windows:?}"
    );

    untrusted
        .shutdown()
        .await
        .expect("untrusted replica shuts down");
    trusted
        .shutdown()
        .await
        .expect("trusted replica shuts down");
}

/// Call one authenticated JSON route on the bound server as reached at `host`.
///
/// # Panics
/// Panics when the request fails or does not return success.
async fn call(
    server: &str,
    host: &str,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Value,
) -> Value {
    let response = journey_http_client(true)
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
    let body: Value = journey_http_client(true)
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

/// POST JSON with a bearer token and assert a 2xx answer.
async fn post(server: &str, token: &str, path: &str, body: Value) -> Value {
    let reply = journey_http_client(true)
        .post(format!("{server}{path}"))
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .header("idempotency-key", uuid::Uuid::now_v7().to_string())
        .json(&body)
        .send()
        .await
        .expect("post sends");
    let status = reply.status();
    let parsed: Value = reply.json().await.unwrap_or(Value::Null);
    assert!(status.is_success(), "POST {path} -> {status}: {parsed}");
    parsed
}

/// The public Keycloak `wyrd-human` connection.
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

/// The public Dex `wyrd-human` connection.
fn dex_connection() -> Value {
    json!({
        "issuer": dex_issuer(),
        "client_id": "wyrd-human",
        "client_auth": "Public",
        "claim_mapping": { "subject": "sub", "email": "email" },
    })
}

/// Stage, test, and activate `connection` as the tenant's Active human connection.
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
    let reply = journey_http_client(true)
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

/// Seed tenant `slug` with a headless `admin` owner and activate `connection`.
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

/// Multi-replica production authentication journey over two real Rust
/// `wyrd-server` replicas sharing one PostgreSQL database, Keycloak, and Dex.
/// Zero Node BFF is started.
///
/// # Panics
/// Panics when setup fails or the Vitest journey does not pass.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Keycloak, Dex, and embedded SPA; run via `mise run test:identity:ui`"]
async fn production_ui_journey() {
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

    direct_rust_trusted_ingress_preserves_sources(&srv, &origin).await;

    let fixture = json!({
        "origin": origin,
        "servers": [server, replica_url],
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
        "peerOwnerKey": peer_owner_key,
        "replacementTenant": REPLACEMENT_TENANT,
        "replacementOwnerKey": replacement_owner_key,
        "users": {
            "admin": { "username": "alice", "password": "alice-password" },
            "reader": { "username": "bob", "password": "wyrd-test" },
            "dex": { "login": DEX_ALICE.0, "password": DEX_ALICE.1 },
        },
    });
    let filter = std::env::var("WYRD_UI_FILTER")
        .ok()
        .filter(|value| !value.is_empty());
    let identity_family = identity_family();
    let selected =
        resolve_family_selection(&identity_family, PRODUCTION_AUTH_CASES, filter.as_deref())
            .expect("production UI case selection is valid");
    let result = if selected.is_empty() {
        Ok(UiVitestOutcome {
            passed: Vec::new(),
            failed: Vec::new(),
            skipped: Vec::new(),
        })
    } else {
        let exact = exact_case_filter(&selected);
        run_ui_vitest(UiVitestRequest {
            suite: ActiveUiSuite::ProductionAuth,
            verify_origins: &[&server, &replica_url],
            fixture,
            filter: Some(&exact),
            required_cases: &selected,
        })
        .await
    };

    replica.shutdown().await.expect("server replica shuts down");
    srv.shutdown().await.expect("server shuts down");
    result.expect("production UI journey passes");
}

/// Establish the deployment's platform root and exchange its disclosed
/// credential for an operator bearer token at the bound `server`.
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

/// Runs the `cases` of the usage suite that `WYRD_UI_FILTER` selects against
/// `origin`, or none when it selects only another suite's. Returns whether any
/// ran.
///
/// # Errors
/// Returns the launcher's diagnostic when a selected case does not pass.
///
/// # Panics
/// Panics when the filter is invalid or matches no Identity case.
async fn run_usage_cases(origin: &str, cases: &[&str]) -> Result<bool, String> {
    run_usage_cases_as(origin, cases, None).await
}

/// [`run_usage_cases`], handing the browser `cookie`: an administrator's
/// session of `ui-usage-other` that signed in too long ago to delete it.
///
/// # Errors
/// As [`run_usage_cases`].
///
/// # Panics
/// As [`run_usage_cases`].
async fn run_usage_cases_as(
    origin: &str,
    cases: &[&str],
    cookie: Option<&str>,
) -> Result<bool, String> {
    let filter = std::env::var("WYRD_UI_FILTER")
        .ok()
        .filter(|value| !value.is_empty());
    let selected = resolve_family_selection(&identity_family(), cases, filter.as_deref())
        .expect("usage UI case selection is valid");
    if selected.is_empty() {
        return Ok(false);
    }
    let member = |username: &str| json!({ "username": username, "password": USAGE_PASSWORD });
    let exact = exact_case_filter(&selected);
    run_ui_vitest(UiVitestRequest {
        suite: ActiveUiSuite::Usage,
        verify_origins: &[origin],
        fixture: json!({
            "origin": origin,
            "tenant": "ui-usage",
            "otherTenant": "ui-usage-other",
            "reader": member("ui-usage-reader-human"),
            "viewer": member("ui-usage-viewer-human"),
            "admin": member("ui-usage-admin-human"),
            "largeTenant": "ui-usage-large",
            "largeReader": member("ui-usage-large-human"),
            "storageTenant": "ui-usage-storage",
            "storageAdmin": member("ui-usage-storage-human"),
            "billedTenant": "test-tenant-1",
            "staleCookie": cookie,
            "operator": member("ui-usage-operator"),
        }),
        filter: Some(&exact),
        required_cases: &selected,
    })
    .await
    .map(|_| true)
}

/// Seeds the `ui-usage-storage` workspace: a member who may read usage and
/// Cards and delete Files, one registered Prompt, and measured standalone
/// Files of 1, 1 and 8 GiB.
///
/// # Panics
/// Panics when seeding, storing or measuring fails.
async fn seed_storage_tenant(srv: &WyrdTestServer, server: &str) {
    use wyrd_spec::auth::Sha256Hex;
    use wyrd_spec::storage::{ObjectDetail, ObjectState, UploadId};

    let slug = "ui-usage-storage";
    let tenant = srv.seed_tenant(slug).await.expect("tenant seeds");
    let admin = srv
        .bootstrap_service_in_tenant(tenant, "ui-usage-storage-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let key = admin.api_key().expect("admin key").expose_secret();
    let token = access_token(server, key).await;
    call(
        server,
        server.trim_start_matches("http://"),
        &token,
        reqwest::Method::PUT,
        &format!("/v1/tenants/{slug}/access/roles/storage_cleaner"),
        json!({ "operations": [
            { "resource": "usage", "action": "read" },
            { "resource": "cards", "action": "read" },
            { "resource": "storage", "action": "delete" },
        ] }),
    )
    .await;
    post(
        server,
        &token,
        &format!("/v1/tenants/{slug}/principals/users"),
        json!({
            "username": "ui-usage-storage-human",
            "password": USAGE_PASSWORD,
            "assignments": [{ "role": "storage_cleaner", "scope": "all" }],
        }),
    )
    .await;
    post(
        server,
        &token,
        &format!("/v1/tenants/{slug}/cards"),
        json!({ "submissions": [{
            "apiVersion": "wyrd/v1", "kind": "Prompt",
            "metadata": { "name": "storage-prompt", "version": "1.0.0" },
            "spec": {
                "provider": "openai", "model": "gpt-test",
                "messages": [{ "role": "user", "content": "Answer." }]
            },
            "artifacts": []
        }] }),
    )
    .await;
    let root = srv.local_storage_root().expect("local storage");
    for (content, gib) in [(b"first", 1), (b"other", 1), (b"large", 8_u64)] {
        let size = gib * 1024 * 1024 * 1024;
        let path = wyrd_storage::tenant_path::evidence(
            tenant,
            &Sha256Hex::digest(content),
            &UploadId::from_uuid(uuid::Uuid::now_v7()),
        );
        let full = root.join(&path.full);
        std::fs::create_dir_all(full.parent().expect("a parent")).expect("directory creates");
        std::fs::File::create(&full)
            .and_then(|file| file.set_len(size))
            .expect("the sparse File writes");
        srv.record_object_for_test(&path, ObjectState::Completed, size, ObjectDetail::default())
            .await
            .expect("the File records");
    }
}

/// The usage report over HTTP and in Chromium: exact accounting of rows the
/// SDK wrote, refusal without `usage:read`, tenant isolation, Files freed
/// before and after capacity is measured again, and an outage that never reads
/// as zero. A second deployment sells plans through the billing simulator, and
/// charges its one purchase once.
///
/// # Panics
/// Panics when seeding, accounting projection, a usage read, a purchase, or a
/// browser case fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "exercises real Bifrost usage accounting against Postgres"]
async fn usage_ui_journey() {
    use bifrost_oracle::usage::{UsageEmitter as _, UsageEntry, UsageSummary};
    use wyrd_client::bifrost::{BifrostOptions, Correlation, TableConfig};
    use wyrd_client::config::ClientConfig;
    use wyrd_client::transport::config::{GrpcConfig, HttpConfig};
    use wyrd_client::{Bifrost, WyrdClient};
    use wyrd_server_outbox::usage::ScribeUsageEmitter;
    use wyrd_spec::usage::UsageSource;

    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let grpc_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let origin = format!("http://{http_addr}");
    let srv = WyrdTestServerBuilder::default()
        .with_bind_addrs_for_test(http_addr, grpc_addr)
        .with_public_url_for_test(&origin)
        .start_bound()
        .await
        .expect("server starts");
    let server = srv.base_url().expect("bound server has a URL").to_owned();
    let tenant = srv.seed_tenant("ui-usage").await.expect("tenant seeds");
    let other = srv
        .seed_tenant("ui-usage-other")
        .await
        .expect("tenant seeds");
    let other_admin = srv
        .bootstrap_service_in_tenant(other, "ui-usage-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let other_key = other_admin.api_key().expect("admin key").expose_secret();
    let admin_key = srv
        .bootstrap_service_in_tenant(tenant, "ui-usage-admin", &["admin"])
        .await
        .expect("admin bootstraps")
        .api_key()
        .expect("admin key")
        .expose_secret()
        .to_owned();
    let host = http_addr.to_string();
    let large = srv
        .seed_tenant("ui-usage-large")
        .await
        .expect("tenant seeds");
    let large_admin = srv
        .bootstrap_service_in_tenant(large, "ui-usage-large-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let large_key = large_admin.api_key().expect("admin key").expose_secret();
    let tokens = [
        ("ui-usage", access_token(&server, &admin_key).await),
        ("ui-usage-large", access_token(&server, large_key).await),
        ("ui-usage-other", access_token(&server, other_key).await),
    ];
    for (key, token) in &tokens {
        call(
            &server,
            &host,
            token,
            reqwest::Method::PUT,
            &format!("/v1/tenants/{key}/access/roles/usage_reader"),
            json!({ "operations": [{ "resource": "usage", "action": "read" }] }),
        )
        .await;
    }
    for ((key, token), username, role) in [
        (&tokens[0], "ui-usage-viewer-human", "viewer"),
        (&tokens[0], "ui-usage-admin-human", "admin"),
        (&tokens[0], "ui-usage-reader-human", "usage_reader"),
        (&tokens[1], "ui-usage-large-human", "usage_reader"),
        (&tokens[2], "ui-usage-admin-human", "admin"),
    ] {
        call(
            &server,
            &host,
            token,
            reqwest::Method::POST,
            &format!("/v1/tenants/{key}/principals/users"),
            json!({
                "username": username,
                "password": USAGE_PASSWORD,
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
        credential: Some(admin_key.into()),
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
    let pricing = serde_json::from_value(json!({
        "schema_version": "1",
        "spec": {
            "currency": "USD",
            "base_fee": "12.5",
            "bifrost_ingress": {
                "included_bytes": 0,
                "overage": { "amount": "0.25", "per_bytes": 1_073_741_824_u64 },
            },
            "object_storage": { "included_gib_month": "0", "overage_per_gib_month": "0.023" },
        },
    }))
    .expect("the pricing decodes");
    let operator = srv.operator_pool();
    let mut conn = operator
        .begin_platform_audited()
        .await
        .expect("an operator connection opens");
    wyrd_sql::queries::tenant_policies::put_usage_pricing(&mut conn, tenant, &pricing)
        .await
        .expect("the operator schedules pricing");
    conn.commit().await.expect("the pricing commits");
    srv.backdate_usage_pricing_for_test(tenant, 1)
        .await
        .expect("the pricing takes effect");
    // The first count a double rounds, beside a second source to sum with it.
    let entry = |source, bytes| UsageEntry {
        accepted_at_micros: chrono::Utc::now().timestamp_micros(),
        source,
        bytes,
        rows: 1,
        objects: 0,
    };
    ScribeUsageEmitter::new(std::sync::Arc::clone(srv.state().bifrost.scribe_outbox()))
        .emit(
            large,
            uuid::Uuid::now_v7(),
            &UsageSummary {
                meter_version: wyrd_spec::usage::USAGE_METER_VERSION,
                entries: vec![
                    entry(UsageSource::Traces, 2),
                    entry(UsageSource::CustomData, 9_007_199_254_740_993),
                ],
            },
        )
        .await
        .expect("large usage is recorded");
    seed_storage_tenant(&srv, &server).await;
    srv.project_usage().await.expect("usage is recorded");

    let http = reqwest::Client::new();
    let reader_resp = post_password_login(
        &http,
        &server,
        &origin,
        "ui-usage",
        "ui-usage-reader-human",
        USAGE_PASSWORD,
    )
    .await
    .expect("usage_reader signs in");
    assert_eq!(reader_resp.status(), reqwest::StatusCode::OK);
    let reader_cookie = tenant_session_cookie(reader_resp.headers(), "ui-usage")
        .expect("usage_reader session cookie");
    let viewer_resp = post_password_login(
        &http,
        &server,
        &origin,
        "ui-usage",
        "ui-usage-viewer-human",
        USAGE_PASSWORD,
    )
    .await
    .expect("viewer signs in");
    assert_eq!(viewer_resp.status(), reqwest::StatusCode::OK);
    let viewer_cookie =
        tenant_session_cookie(viewer_resp.headers(), "ui-usage").expect("viewer session cookie");

    let now = chrono::Utc::now();
    let from = (now - chrono::TimeDelta::days(1)).to_rfc3339();
    let to = (now + chrono::TimeDelta::days(1)).to_rfc3339();
    let usage_query = [
        ("from", from.as_str()),
        ("to", to.as_str()),
        ("granularity", "day"),
    ];

    // 1. usage_reader sees exact 6 logical bytes of custom_data.
    let ok_resp = http
        .get(format!("{server}/v1/tenants/ui-usage/usage"))
        .query(&usage_query)
        .header("cookie", &reader_cookie)
        .send()
        .await
        .expect("usage reads");
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
    let report: Value = ok_resp.json().await.expect("usage report json");
    let custom_bytes = report["totals"]
        .as_array()
        .expect("totals array")
        .iter()
        .find(|entry| entry["source"] == "custom_data")
        .and_then(|entry| entry["bytes"].as_u64())
        .unwrap_or_else(|| panic!("expected custom_data total in {report}"));
    assert_eq!(
        custom_bytes, 6,
        "exact logical bytes across a/bb/ccc: {report}"
    );

    // 2. viewer without usage:read is refused 403 RBAC, never zero.
    let denied = http
        .get(format!("{server}/v1/tenants/ui-usage/usage"))
        .query(&usage_query)
        .header("cookie", &viewer_cookie)
        .send()
        .await
        .expect("denied usage reads");
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
    let denied_body: Value = denied.json().await.expect("denied json");
    assert_eq!(denied_body["code"], "WYRD_PERMISSION_403_DENIED_RBAC");

    // 3. Cross-tenant isolation: ui-usage cookie cannot read ui-usage-other.
    let cross = http
        .get(format!("{server}/v1/tenants/ui-usage-other/usage"))
        .query(&usage_query)
        .header("cookie", &reader_cookie)
        .send()
        .await
        .expect("cross-tenant usage reads");
    assert_eq!(cross.status(), reqwest::StatusCode::UNAUTHORIZED);

    let available = run_usage_cases(&origin, USAGE_AVAILABLE_CASES).await;
    let cleanup = run_usage_cases(&origin, USAGE_CLEANUP_CASES).await;
    srv.project_usage().await.expect("storage is measured");
    let measured = run_usage_cases(&origin, USAGE_MEASURED_CASES).await;

    // 4. Unreadable accounting surfaces unavailable problem (5xx), never zero.
    sqlx::query("DELETE FROM vala.usage_accounting")
        .execute(srv.operator_pool().pool())
        .await
        .expect("accounting becomes unreadable");
    let unavailable = http
        .get(format!("{server}/v1/tenants/ui-usage/usage"))
        .query(&usage_query)
        .header("cookie", &reader_cookie)
        .send()
        .await
        .expect("unavailable usage reads");
    assert!(
        unavailable.status().is_server_error(),
        "unreadable accounting must return 5xx, got {}",
        unavailable.status()
    );

    let unavailable = run_usage_cases(&origin, USAGE_UNAVAILABLE_CASES).await;

    srv.shutdown().await.expect("server shuts down");
    available.expect("usage UI journey passes");
    cleanup.expect("storage cleanup UI journey passes");
    measured.expect("measured storage UI journey passes");
    unavailable.expect("unavailable usage UI journey passes");
    hosted_usage_cases().await;
}

/// Run the hosted usage cases against a fresh deployment whose billing
/// authority is a [`BillingSimulator`], then check what it charged.
///
/// # Panics
/// Panics when seeding or a browser case fails, or when the purchase or
/// the upgrade was not charged exactly once.
async fn hosted_usage_cases() {
    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let grpc_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let origin = format!("http://{http_addr}");
    let simulator = BillingSimulator::start().expect("the billing simulator starts");
    simulator.send_notices_to(Some(&origin));
    let journal = tempfile::tempdir().expect("journal directory");
    let srv = WyrdTestServerBuilder::default()
        .with_bind_addrs_for_test(http_addr, grpc_addr)
        .with_public_url_for_test(&origin)
        .with_billing_for_test(&simulator)
        .with_deletion_journal_for_test(journal.path(), 35)
        .start_bound()
        .await
        .expect("server starts");
    let mut tenants = vec![srv.data_tenant_id()];
    let slugs = [
        "test-tenant-1",
        "ui-usage",
        "ui-usage-other",
        "ui-usage-shared",
    ];
    for slug in &slugs[1..] {
        tenants.push(srv.seed_tenant(slug).await.expect("tenant seeds"));
    }
    let mut tokens = Vec::new();
    for (tenant, slug) in tenants.iter().copied().zip(slugs) {
        let admin = srv
            .bootstrap_service_in_tenant(tenant, "ui-usage-admin", &["admin"])
            .await
            .expect("admin bootstraps");
        let key = admin.api_key().expect("admin key").expose_secret();
        tokens.push(access_token(&origin, key).await);
        call(
            &origin,
            &http_addr.to_string(),
            tokens.last().expect("just pushed"),
            reqwest::Method::POST,
            &format!("/v1/tenants/{slug}/principals/users"),
            json!({
                "username": "ui-usage-admin-human",
                "password": USAGE_PASSWORD,
                "assignments": [{ "role": "admin", "scope": "all" }],
            }),
        )
        .await;
    }
    billed_workspace(&srv, &simulator, &tokens[0]).await;
    // The service administrator, not the person who reads the page, starts it.
    let route = "/v1/tenants/ui-usage-shared/tenant/subscription";
    let shared = async |method, body| {
        call(
            &origin,
            &http_addr.to_string(),
            &tokens[3],
            method,
            route,
            body,
        )
        .await
    };
    let quoted = shared(reqwest::Method::GET, Value::Null).await;
    let started = json!({
        "request_id": uuid::Uuid::now_v7(),
        "plan": "team",
        "catalog_revision": quoted["catalog_revision"],
        "expected_revision": quoted["policy_revision"],
        "quoted_at": quoted["quoted_at"],
        "acknowledge_shorter_retention": true,
    });
    shared(reqwest::Method::POST, started).await;
    let hosted = run_usage_cases(&origin, USAGE_HOSTED_CASES).await;
    let charges = simulator.charges();
    let deletion = deletion_cases(&srv, &origin, &tokens[2], tenants[2]).await;
    let mut recovery = Vec::new();
    for (case, stage) in USAGE_RECOVERY_CASES.iter().zip(DelinquencyStage::ALL) {
        unpaid_workspace(&srv, &simulator, &tokens[0], stage).await;
        simulator.set_outage(stage == DelinquencyStage::Grace);
        recovery.push(run_usage_cases(&origin, &[*case]).await);
        simulator.set_outage(false);
    }
    // The page signs in as an operator, who the deployment has to have first.
    let operator = operator_token(&srv, &origin).await;
    call(
        &origin,
        &http_addr.to_string(),
        &operator,
        reqwest::Method::POST,
        "/platform/admins",
        json!({ "name": "ui-usage-operator", "password": USAGE_PASSWORD }),
    )
    .await;
    recovery.push(run_usage_cases(&origin, USAGE_REFERRAL_CASES).await);
    srv.shutdown().await.expect("server shuts down");
    deletion.expect("deletion UI journey passes");
    if hosted.expect("hosted usage UI journey passes") {
        let charged: Vec<_> = charges
            .iter()
            .filter(|charge| charge.tenant != tenants[0])
            .map(|charge| (charge.tenant, charge.amount.as_str()))
            .collect();
        assert_eq!(
            charged,
            [(tenants[1], "15"), (tenants[1], "34")],
            "a purchase and an upgrade are one charge each"
        );
    }
    for case in recovery {
        case.expect("payment recovery UI journey passes");
    }
}

/// Run the deletion cases over `tenant`, whose administrators `token` belongs
/// to: first from a session that signed in six minutes ago, then once the
/// scheduled deletion's recovery is over and an operator's hold keeps its
/// data.
///
/// # Errors
/// Returns the launcher's diagnostic when a selected case does not pass.
///
/// # Panics
/// Panics when seeding fails.
async fn deletion_cases(
    srv: &WyrdTestServer,
    origin: &str,
    token: &str,
    tenant: wyrd_spec::DataTenantId,
) -> Result<(), String> {
    call(
        origin,
        origin.trim_start_matches("http://"),
        token,
        reqwest::Method::POST,
        "/v1/tenants/ui-usage-other/principals/users",
        json!({
            "username": "ui-usage-viewer-human",
            "password": USAGE_PASSWORD,
            "assignments": [{ "role": "viewer", "scope": "all" }],
        }),
    )
    .await;
    let signed_in = post_password_login(
        &reqwest::Client::new(),
        origin,
        origin,
        "ui-usage-other",
        "ui-usage-admin-human",
        USAGE_PASSWORD,
    )
    .await
    .expect("the administrator signs in");
    let cookie = tenant_session_cookie(signed_in.headers(), "ui-usage-other")
        .expect("the administrator's session cookie");
    let pool = srv.pg_fixture().superuser_pool().expect("superuser pool");
    sqlx::query(
        "UPDATE wyrd.auth_browser_sessions
            SET created_at = created_at - interval '6 minutes',
                expires_at = expires_at - interval '6 minutes'
          WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .execute(&pool)
    .await
    .expect("the session ages");
    if !run_usage_cases_as(origin, DELETION_CASES, Some(&cookie)).await? {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO platform.workspace_holds
             (data_tenant_id, hold_id, reason, placed_by, placed_at)
         VALUES ($1, gen_random_uuid(), 'dispute', gen_random_uuid(), statement_timestamp())",
    )
    .bind(tenant.as_uuid())
    .execute(&pool)
    .await
    .expect("the hold is placed");
    sqlx::query(
        "UPDATE platform.workspace_deletions SET recover_until = statement_timestamp()
          WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .execute(&pool)
    .await
    .expect("the recovery ends");
    run_usage_cases(origin, DELETION_ENDED_CASES)
        .await
        .map(|_| ())
}

/// Seed a lightweight workspace, human user, and known personal credentials
/// directly on `srv` for the Account SPA journey.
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
        "dataTenantId": tenant.to_string(),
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

/// The confidential Keycloak connection of [`SECRETS_TENANT`].
fn confidential_connection() -> Value {
    let mut connection = keycloak_connection();
    connection["client_id"] = json!("wyrd-human-confidential");
    connection["client_auth"] = json!("SecretPost");
    connection["client_secret"] = json!("wyrd-human-confidential-secret");
    connection
}

/// One stored secret as its owner opens it.
#[derive(Debug, Clone, PartialEq)]
struct StoredSecret {
    /// The nonsecret settings a replacement must keep.
    settings: Value,
    /// The opened value.
    value: Value,
    /// The envelope bytes at rest.
    envelope: Vec<u8>,
}

/// The nonsecret settings and opened client secret of `issuer`.
///
/// # Panics
/// Panics when `issuer` authenticates without a client secret.
fn issuer_parts(issuer: &TrustedIssuer) -> (Value, Value) {
    let (method, secret) = match &issuer.client_auth {
        ClientAuth::SecretPost(secret) => ("post", secret),
        ClientAuth::SecretBasic(secret) => ("basic", secret),
        other => panic!("a secret method, got {other:?}"),
    };
    let settings = json!({
        "issuer": issuer.issuer.to_string(),
        "client_id": issuer.client_id,
        "audience": issuer.expected_audience,
        "method": method,
        "group_role_map": issuer.group_role_map,
        "default_roles": issuer.default_roles,
        "claims": format!("{:?}", issuer.claim_mapping),
    });
    (settings, json!(secret.expose_secret()))
}

/// [`SECRETS_TENANT`] with real records of every secret owner, and what each
/// stored before the browser changed any of them.
struct SecretsWorkspace {
    /// The seeded tenant.
    tenant: DataTenantId,
    /// Every stored secret at seeding, by name.
    before: BTreeMap<String, StoredSecret>,
}

impl SecretsWorkspace {
    /// Seed two Gateway keys, four notification connections, two trusted
    /// issuers, and an active confidential company connection with a staged
    /// replacement at another issuer. Returns the workspace and the fixture
    /// its browser cases read.
    ///
    /// # Panics
    /// Panics when any owner refuses its record.
    async fn seed(srv: &WyrdTestServer, server: &str, host: &str) -> (Self, Value) {
        let mut fixture =
            seed_account_tenant(srv, server, SECRETS_TENANT, "gamma", 1, false, false).await;
        let tenant = fixture["dataTenantId"]
            .as_str()
            .expect("tenant id")
            .parse()
            .expect("valid tenant id");
        let admin_key = fixture["adminKey"].as_str().expect("admin key").to_owned();
        activate_connection(
            server,
            host,
            SECRETS_TENANT,
            &admin_key,
            confidential_connection(),
            KEYCLOAK_ALICE,
        )
        .await;

        let gateway = |name: &str| {
            json!({ "name": name, "provider": "openai",
                "source": { "managed_secret": { "secret": format!("sk-seeded-{name}") } } })
        };
        let issuer = |issuer: String, secret: &str| {
            json!({ "issuer": issuer, "expected_audience": "wyrd", "client_id": "workload-client",
                "client_auth": "SecretPost", "client_secret": secret,
                "claim_mapping": { "subject": "sub" }, "principal_kind": "workload" })
        };
        let replacement = json!({
            "issuer": format!("{}-2", keycloak_issuer().trim_end_matches('/')),
            "client_id": "wyrd-human-replacement", "client_auth": "SecretBasic",
            "client_secret": "staged-seeded-secret",
            "claim_mapping": { "subject": "sub", "email": "email" },
            "group_role_map": { "staged-admins": ["admin"] },
        });
        let token = access_token(server, &admin_key).await;
        for (method, path, body) in [
            (
                reqwest::Method::PUT,
                "/admin/gateway/provider-credentials/gw-renewed",
                gateway("gw-renewed"),
            ),
            (
                reqwest::Method::PUT,
                "/admin/gateway/provider-credentials/gw-replaced",
                gateway("gw-replaced"),
            ),
            (
                reqwest::Method::POST,
                "/operator-connections",
                json!({
                "provider": "slack", "name": "ops-slack", "workspace_id": "T0001",
                "bot_token": "xoxb-seeded-slack" }),
            ),
            (
                reqwest::Method::POST,
                "/operator-connections",
                json!({
                "provider": "pager_duty", "name": "ops-pager",
                "integration_key": "seeded-pager-key" }),
            ),
            (
                reqwest::Method::POST,
                "/operator-connections",
                json!({
                "provider": "http", "name": "ops-header", "origin": "https://hooks.example.com",
                "auth": { "scheme": "header", "name": "X-Api-Key", "value": "seeded-header-value" } }),
            ),
            (
                reqwest::Method::POST,
                "/operator-connections",
                json!({
                "provider": "http", "name": "ops-basic", "origin": "https://basic.example.com",
                "auth": { "scheme": "basic", "username": "seeded-user", "password": "seeded-password" } }),
            ),
            (
                reqwest::Method::POST,
                "/admin/trusted-issuers",
                issuer(keycloak_issuer(), "seeded-issuer-one"),
            ),
            (
                reqwest::Method::POST,
                "/admin/trusted-issuers",
                issuer(dex_issuer(), "seeded-issuer-two"),
            ),
            (
                reqwest::Method::PUT,
                "/identity/oidc/candidate",
                replacement.clone(),
            ),
        ] {
            let path = format!("/v1/tenants/{SECRETS_TENANT}{path}");
            call(server, host, &token, method, &path, body).await;
        }

        let before = Self::read(srv, tenant).await;
        let mut seeded: Vec<&str> = vec!["staged-seeded-secret"];
        for stored in before.values() {
            match &stored.value {
                Value::Object(parts) => seeded.extend(parts.values().filter_map(Value::as_str)),
                value => seeded.extend(value.as_str()),
            }
        }
        fixture["seededSecrets"] = json!(seeded);
        fixture["replacements"] = Self::replacements();
        fixture["active"] =
            json!({ "issuer": keycloak_issuer(), "clientId": "wyrd-human-confidential" });
        fixture["staged"] =
            json!({ "issuer": replacement["issuer"], "clientId": replacement["client_id"] });
        fixture["issuers"] = json!({ "replaced": keycloak_issuer(), "renewed": dex_issuer() });
        (Self { tenant, before }, fixture)
    }

    /// The value the browser submits for each secret it replaces, by name.
    fn replacements() -> Value {
        json!({
            "gw-replaced": "sk-browser-replacement",
            "ops-slack": "xoxb-browser-replacement",
            "ops-header": "browser-header-replacement",
            "ops-basic": { "username": "browser-user", "password": "browser-password" },
            "issuer": "browser-issuer-replacement",
        })
    }

    /// Open every secret `tenant` stores through the owner that uses it.
    ///
    /// # Panics
    /// Panics when a secret is missing or does not open.
    async fn read(srv: &WyrdTestServer, tenant: DataTenantId) -> BTreeMap<String, StoredSecret> {
        let state = srv.state();
        let kms = state
            .auth
            .kms
            .as_deref()
            .expect("the server has a key service");
        let mut stored = BTreeMap::new();
        let mut conn = srv.tenant_conn_for(tenant).await.expect("tenant conn");

        for name in ["gw-renewed", "gw-replaced"] {
            let (provider, status, envelope) = gateway_credential_secret(&mut conn, name)
                .await
                .expect("credential reads")
                .expect("credential exists");
            let envelope = envelope.expect("a managed credential");
            let opened = kms
                .open(
                    &SecretContext {
                        scope: SecretScope::Tenant(tenant),
                        purpose: SecretPurpose::GatewayProviderCredential,
                        owner: name,
                        authority: &[&provider],
                        version: None,
                    },
                    &envelope,
                )
                .await
                .expect("credential opens");
            stored.insert(
                name.to_owned(),
                StoredSecret {
                    settings: json!({ "provider": provider, "state": status }),
                    value: json!(std::str::from_utf8(&opened).expect("a key is UTF-8")),
                    envelope,
                },
            );
        }

        for view in list_connections(&mut conn, None, None)
            .await
            .expect("connections list")
        {
            let row = get_connection(&mut conn, view.connection_id)
                .await
                .expect("connection reads")
                .expect("connection exists");
            let opened = state
                .operator_secrets
                .open(tenant, &row)
                .await
                .expect("connection opens");
            let mut value: Value = serde_json::from_slice(&opened).expect("secret is JSON");
            let kind = value
                .as_object_mut()
                .and_then(|parts| parts.remove("kind"))
                .expect("secret kind");
            if kind == "token" {
                value = value["value"].take();
            }
            stored.insert(
                row.view.name.as_str().to_owned(),
                StoredSecret {
                    settings: json!({ "id": row.view.connection_id, "config": row.view.config, "status": row.view.status }),
                    value,
                    envelope: row.sealed.envelope,
                },
            );
        }
        conn.commit().await.expect("reads commit");

        for issuer in state
            .auth
            .trusted_issuer_resolver
            .as_ref()
            .expect("issuer resolver")
            .trusted_issuers(&tenant)
            .await
            .expect("issuers open")
        {
            let (settings, value) = issuer_parts(&issuer);
            let url = issuer.issuer.to_string();
            let envelope = srv
                .trusted_issuer_secret_ciphertext(tenant, &url)
                .await
                .expect("issuer reads")
                .expect("issuer stores a secret");
            stored.insert(
                url.trim_end_matches('/').to_owned(),
                StoredSecret {
                    settings,
                    value,
                    envelope,
                },
            );
        }

        let active = state
            .auth
            .human_connections
            .as_ref()
            .expect("human connections")
            .active_connection(tenant)
            .await
            .expect("active connection opens")
            .expect("a connection is active");
        let (mut settings, value) = issuer_parts(&active.trusted);
        settings["id"] = json!(active.binding.connection_id);
        settings["revision"] = json!(active.binding.connection_revision);
        let envelope = srv
            .human_connection_secret_ciphertext(tenant, "Active")
            .await
            .expect("connection reads")
            .expect("connection stores a secret");
        stored.insert(
            "company".to_owned(),
            StoredSecret {
                settings,
                value,
                envelope,
            },
        );
        stored
    }

    /// Check what [`SECRETS_CASE`] left at rest: each replaced secret opens to
    /// the submitted value, each renewed one to its old value in a new
    /// envelope, and every owner kept its nonsecret settings.
    ///
    /// # Panics
    /// Panics when any stored secret differs.
    async fn verify(&self, srv: &WyrdTestServer) {
        let after = Self::read(srv, self.tenant).await;
        assert_eq!(
            after.keys().collect::<Vec<_>>(),
            self.before.keys().collect::<Vec<_>>()
        );
        let issuer = |url: String| url.trim_end_matches('/').to_owned();
        let mut replaced = Self::replacements();
        let submitted = replaced["issuer"].take();
        replaced[issuer(keycloak_issuer())] = submitted;
        let renewed = [
            "gw-renewed".to_owned(),
            "ops-pager".to_owned(),
            issuer(dex_issuer()),
            "company".to_owned(),
        ];
        for (name, old) in &self.before {
            let new = &after[name];
            assert_eq!(new.settings, old.settings, "{name} keeps its settings");
            assert_ne!(new.envelope, old.envelope, "{name} is sealed again");
            if renewed.contains(name) {
                assert_eq!(new.value, old.value, "{name} keeps its value");
            } else {
                assert_eq!(
                    new.value, replaced[name],
                    "{name} holds the submitted value"
                );
            }
        }
    }
}

/// A mock Slack at `/slack` and PagerDuty at `/pagerduty`.
///
/// Slack does not know the channel `C-REFUSED` and answers for `C-SLOW` only
/// after a notification test has given up.
async fn notification_provider() -> wiremock::MockServer {
    use wiremock::matchers::{body_partial_json, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let provider = MockServer::start().await;
    let refused = json!({ "ok": false, "error": "channel_not_found" });
    let posted = ResponseTemplate::new(200).set_body_json(json!({ "ok": true }));
    for (channel, reply) in [
        (
            "C-REFUSED",
            ResponseTemplate::new(200).set_body_json(refused),
        ),
        ("C-SLOW", posted.clone().set_delay(Duration::from_secs(30))),
    ] {
        Mock::given(path("/slack"))
            .and(body_partial_json(json!({ "channel": channel })))
            .respond_with(reply)
            .with_priority(1)
            .mount(&provider)
            .await;
    }
    for (route, reply) in [
        ("/slack", posted),
        ("/pagerduty", ResponseTemplate::new(202)),
    ] {
        Mock::given(path(route))
            .respond_with(reply)
            .mount(&provider)
            .await;
    }
    provider
}

/// Require that `provider` received one request for each test the `selected`
/// cases confirmed, in order, and none for a cancelled, refused, or
/// unanswered-and-repeated one.
///
/// # Panics
/// Panics when the received targets differ or a request body is not JSON.
async fn verify_notifications(provider: &wiremock::MockServer, selected: &[&str]) {
    let targets: Vec<String> = provider
        .received_requests()
        .await
        .expect("the provider records requests")
        .iter()
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).expect("JSON body");
            body["channel"]
                .as_str()
                .or_else(|| body["payload"]["custom_details"]["wyrd_route"].as_str())
                .expect("a channel or route")
                .to_owned()
        })
        .collect();
    let mut expected = Vec::new();
    for (case, sent) in [
        (
            NOTIFICATIONS_CASE,
            &[
                "C-DRAFT",
                "C-SAVED",
                "C-REFUSED",
                "C-SLOW",
                "payments-primary",
            ][..],
        ),
        (
            NOTIFICATION_GRANTS_CASE,
            &["C-EXACT", "C-NEW", "C-EDITED"][..],
        ),
    ] {
        if selected.contains(&case) {
            expected.extend_from_slice(sent);
        }
    }
    assert_eq!(targets, expected);
}

/// Direct Rust-served Account, shell, and 003B Board-transfer Chromium journey.
///
/// Runs `tests/account.integration.test.ts` directly against one bound
/// `WyrdTestServer` with `WYRD_PUBLIC_URL` matching its bound listener address
/// Resolve the single family filter that governs `board_ui_journey` for a given
/// suite selection: `Providers` belongs to the Identity family (`WYRD_UI_FILTER`),
/// while `Core` and `Full` belong to the Board family (`WYRD_UI_BOARD_FILTER`).
fn family_filter_for_board_selection(
    selection: BoardSuiteSelection,
    board_filter: Option<&str>,
    identity_filter: Option<&str>,
) -> Option<String> {
    let raw = match selection {
        BoardSuiteSelection::Providers => identity_filter,
        BoardSuiteSelection::Core | BoardSuiteSelection::Full => board_filter,
    };
    raw.filter(|f| !f.is_empty()).map(str::to_owned)
}

/// Real Chromium Account and embedded-SPA journeys directly against one bound
/// Rust `WyrdTestServer` serving two seeded workspaces with real PostgreSQL
/// and zero Node BFF. `WYRD_UI_BOARD_SUITE` selects `'account'` (default:
/// 10 provider-independent cases), `'providers'` (2 Mailpit/Keycloak/Dex cases),
/// or `'full'` (all 12 cases).
///
/// # Panics
/// Panics on unknown suite selection, absent provider prerequisites, or any
/// failed Vitest assertion.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires embedded SPA and Chromium; run via `mise run test:board:ui`"]
async fn board_ui_journey() {
    const EXPECTED_SOCIAL_PROVIDERS: [&str; 2] = ["google", "github"];
    let suite_env = std::env::var("WYRD_UI_BOARD_SUITE").ok();
    let selection = parse_board_suite(suite_env.as_deref()).unwrap_or_else(|err| panic!("{err}"));
    let board_filter = std::env::var("WYRD_UI_BOARD_FILTER").ok();
    let identity_filter = std::env::var("WYRD_UI_FILTER").ok();
    let user_filter = family_filter_for_board_selection(
        selection,
        board_filter.as_deref(),
        identity_filter.as_deref(),
    );

    let needs_providers = matches!(
        selection,
        BoardSuiteSelection::Providers | BoardSuiteSelection::Full
    );
    let provider_env = if needs_providers {
        Some(
            require_provider_env(
                std::env::var("WYRD_TEST_MAILPIT_SMTP").ok(),
                std::env::var("WYRD_TEST_MAILPIT_API").ok(),
                std::env::var("WYRD_KEYCLOAK_ISSUER").ok(),
                std::env::var("WYRD_DEX_ISSUER").ok(),
            )
            .unwrap_or_else(|err| panic!("{err}")),
        )
    } else {
        require_provider_env(
            std::env::var("WYRD_TEST_MAILPIT_SMTP").ok(),
            std::env::var("WYRD_TEST_MAILPIT_API").ok(),
            std::env::var("WYRD_KEYCLOAK_ISSUER").ok(),
            std::env::var("WYRD_DEX_ISSUER").ok(),
        )
        .ok()
    };

    let google_mock = wiremock::MockServer::start().await;
    let github_mock = wiremock::MockServer::start().await;
    let notification_mock = notification_provider().await;
    let notification_url = |route: &str| {
        format!("{}{route}", notification_mock.uri())
            .parse()
            .expect("notification provider URL")
    };
    let github_app = wyrd_testing::github::GithubAppMock::start().expect("GitHub App mock starts");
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
        .with_github_app_for_test(&github_app)
        .with_social_endpoints_for_test(wyrd_server::config::SocialConfig {
            google_issuer: Some(google_mock.uri()),
            github_url: Some(github_mock.uri()),
            github_api_url: Some(github_mock.uri()),
            ..Default::default()
        })
        .with_provider_endpoints_for_test(ProviderEndpoints {
            slack: notification_url("/slack"),
            pager_duty: notification_url("/pagerduty"),
        })
        .with_request_gate_for_test(gate)
        // Gateway calls dispatch over HTTP, and only to local mocks: a case
        // deploys its own provider, and no built-in adapter leaves this host.
        .with_gateway_provider_root_for_test(google_mock.uri().parse().expect("mock url"))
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

    let mut secrets = None;
    if let Some(ProviderEnv {
        mailpit: (smtp, api),
        oidc: (kc, dex),
    }) = provider_env
    {
        let (host, port) = smtp
            .rsplit_once(':')
            .expect("WYRD_TEST_MAILPIT_SMTP is host:port");
        let port: u16 = port.parse().expect("mailpit SMTP port is u16");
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
            tokio::time::sleep(Duration::from_millis(50)).await;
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

        let account_host = http_addr.to_string();
        let http = reqwest::Client::new();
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
        assert_eq!(sso_methods_resp.status(), reqwest::StatusCode::OK);
        let sso_methods: Value = sso_methods_resp.json().await.expect("sso methods json");
        assert_eq!(sso_methods["company_sso"], true, "{sso_methods}");
        assert_eq!(sso_methods["password"], true, "{sso_methods}");
        assert_eq!(
            sso_methods["providers"],
            json!(EXPECTED_SOCIAL_PROVIDERS),
            "{sso_methods}"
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
            provider_sign_in(&auth_url, KEYCLOAK_ALICE.0, KEYCLOAK_ALICE.1, &callback_uri).await;
        let callback_resp = policy_client
            .get(format!(
                "{server}/auth/callback?{}",
                returned.query().unwrap_or_default()
            ))
            .header("cookie", &login_cookie)
            .send()
            .await
            .expect("callback responds");
        assert_eq!(callback_resp.status(), reqwest::StatusCode::SEE_OTHER);
        let session_cookie = tenant_session_cookie(callback_resp.headers(), "board-sso-only")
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
        assert_eq!(policy_resp.status(), reqwest::StatusCode::OK);
        let mandatory_methods: Value = policy_client
            .get(format!(
                "{server}/auth/browser/methods?tenant=board-sso-only"
            ))
            .send()
            .await
            .expect("mandatory methods")
            .json()
            .await
            .expect("mandatory methods json");
        assert_eq!(mandatory_methods["company_sso"], true);
        assert_eq!(mandatory_methods["password"], false);
        fixture["mandatorySsoTenant"] = json!({
            "key": "board-sso-only",
            "adminKey": mandatory_owner_key,
            "provider": "keycloak",
            "username": KEYCLOAK_ALICE.0,
            "password": KEYCLOAK_ALICE.1,
            "expectedMethods": mandatory_methods,
        });
        let (workspace, secrets_fixture) =
            SecretsWorkspace::seed(&srv, &server, &account_host).await;
        fixture["secretsTenant"] = secrets_fixture;
        secrets = Some(workspace);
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

    let suite_cases: Vec<&str> = match selection {
        BoardSuiteSelection::Core => ACCOUNT_CORE_CASES.to_vec(),
        BoardSuiteSelection::Providers => ACCOUNT_PROVIDER_CASES.to_vec(),
        BoardSuiteSelection::Full => {
            let mut all = ACCOUNT_CORE_CASES.to_vec();
            all.extend_from_slice(ACCOUNT_PROVIDER_CASES);
            all
        }
    };
    let board_cases: Vec<&str> = match selection {
        BoardSuiteSelection::Core | BoardSuiteSelection::Full => BOARD_INVESTIGATION_CASES.to_vec(),
        BoardSuiteSelection::Providers => Vec::new(),
    };
    let mut family_cases = suite_cases.clone();
    family_cases.extend_from_slice(&board_cases);
    if matches!(selection, BoardSuiteSelection::Providers) {
        family_cases = identity_family();
    }
    let selected = resolve_family_selection(&family_cases, &suite_cases, user_filter.as_deref())
        .expect("Account UI case selection is valid");
    let selected_board = if board_cases.is_empty() {
        Vec::new()
    } else {
        resolve_family_selection(&family_cases, &board_cases, user_filter.as_deref())
            .expect("Board investigation UI case selection is valid")
    };
    let result = if selected.is_empty() {
        Ok(UiVitestOutcome {
            passed: Vec::new(),
            failed: Vec::new(),
            skipped: Vec::new(),
        })
    } else {
        let exact = exact_case_filter(&selected);
        run_ui_vitest(UiVitestRequest {
            suite: ActiveUiSuite::Account,
            verify_origins: &[&account_origin],
            fixture: fixture.clone(),
            filter: Some(&exact),
            required_cases: &selected,
        })
        .await
    };
    if result.is_ok() && selected.contains(&SECRETS_CASE) {
        secrets
            .as_ref()
            .expect("the stored-secret workspace is seeded with its providers")
            .verify(&srv)
            .await;
    }
    if result.is_ok() {
        verify_notifications(&notification_mock, &selected).await;
    }
    let board_result = if result.is_err() || selected_board.is_empty() {
        Ok(UiVitestOutcome {
            passed: Vec::new(),
            failed: Vec::new(),
            skipped: Vec::new(),
        })
    } else {
        // Seed one real execution on `board-a` carrying a pending approval occurrence,
        // 205 invocations (spanning 2 pages at limit=200), and 2 same-name publications
        // at distinct (item, iteration, attempt) coordinates for the Chromium proof.
        let mut board_fixture = fixture;
        let board_a_id: wyrd_spec::DataTenantId = board_fixture["tenants"][0]["dataTenantId"]
            .as_str()
            .expect("board-a dataTenantId")
            .parse()
            .expect("valid board-a DataTenantId");
        let vf =
            wyrd_testing::verification::VerificationFixture::provision(srv.state(), board_a_id)
                .await
                .expect("board-a verification fixture");
        // A destination and a GitHub installation come from flows outside this
        // suite, so the launcher seeds the ones the Registry journey declares
        // against; the journey registers its own Cards.
        let board_admin = access_token(
            &server,
            board_fixture["tenants"][0]["adminKey"]
                .as_str()
                .expect("board-a admin key"),
        )
        .await;
        let connected = reqwest::Client::new()
            .post(format!(
                "{server}/v1/tenants/{}/operator-connections",
                board_fixture["tenants"][0]["key"]
                    .as_str()
                    .expect("board-a key")
            ))
            .header("x-wyrd-access-token", format!("Bearer {board_admin}"))
            .json(&json!({ "provider": "slack", "name": "board-slack",
                           "workspace_id": "T0001", "bot_token": "xoxb-board-tests" }))
            .send()
            .await
            .expect("connection create responds");
        assert_eq!(connected.status(), reqwest::StatusCode::CREATED);
        vf.destination(
            "board-alerts",
            &json!({ "kind": "slack", "connection": "board-slack",
                     "channel_id": "C0001", "text": "verification failed" }),
        )
        .await
        .expect("board destination stores");
        let mut conn = srv
            .tenant_conn_for(board_a_id)
            .await
            .expect("board-a tenant connection");
        sqlx::query(
            "INSERT INTO wyrd.github_installations
                 (data_tenant_id, connection_id, revision, host, installation_id, repositories,
                  connected_at)
             VALUES ($1, $2, 1, $3, 101,
                     '[{\"repository_id\":\"836214729\",\"full_name\":\"acme/board\"}]'::jsonb,
                     statement_timestamp())",
        )
        .bind(board_a_id.as_uuid())
        .bind(uuid::Uuid::now_v7())
        .bind(github_app.host())
        .execute(&mut **conn.transaction())
        .await
        .expect("board-a GitHub installation stores");
        conn.commit().await.expect("installation commits");
        let (board_subject, _) = vf
            .service("board-approval-svc")
            .await
            .expect("board approval service");
        let board_verifier = vf
            .drift_verifier("board-approval-verifier")
            .await
            .expect("board approval verifier");
        vf.submit(
            &board_verifier,
            &board_subject,
            std::collections::BTreeMap::new(),
        )
        .await
        .expect("board approval execution submits");
        let emit_step = wyrd_spec::verification::TaskId::new("emit").expect("emit step");
        let (board_exec_id, board_approval_id) = vf
            .seed_board_execution_evidence(
                srv.state(),
                205,
                "signoff",
                "Ship this verified release?",
                &[
                    (
                        wyrd_spec::verification::execution::Producer {
                            step_id: emit_step.clone(),
                            item_index: Some(0),
                            iteration_index: Some(0),
                            attempt: 1,
                        },
                        "report",
                        b"Attempt 1 payload\n".to_vec(),
                    ),
                    (
                        wyrd_spec::verification::execution::Producer {
                            step_id: emit_step,
                            item_index: Some(0),
                            iteration_index: Some(0),
                            attempt: 2,
                        },
                        "report",
                        b"Attempt 2 exact payload\n".to_vec(),
                    ),
                ],
            )
            .await
            .expect("board execution evidence seeds");
        let runner_evidence = vf
            .seed_board_runner_evidence(srv.state(), &board_subject, &board_verifier)
            .await
            .expect("board runner evidence seeds");
        srv.flush_bifrost().await.expect("flush board execution");
        board_fixture["boardExecution"] = json!({
            "executionId": board_exec_id.to_string(),
            "approvalId": board_approval_id.to_string(),
            "verifierUid": board_verifier.to_string(),
            "subjectUid": board_subject.to_string(),
        });
        board_fixture["runnerEvidence"] = runner_evidence;

        // The GitHub user and installation `board-b` connects in its journey.
        github_app.add_installation(202, &[(5252, "beta/storefront"), (5353, "beta/payments")]);
        github_app.add_user("beta-owner", &[202]);
        github_app.sign_in("beta-owner");
        github_app.install_target(202);
        if selected_board
            .iter()
            .any(|case| case.starts_with("Settings Overview"))
        {
            // Accepted ingress is published in the background and storage is
            // measured hourly; the journey reads what the seeds above cost.
            board_fixture["ingress"] = record_board_ingress(&srv, board_a_id).await;
            srv.project_usage().await.expect("usage is recorded");
        }
        let reviews = if selected_board
            .iter()
            .any(|case| case.starts_with("Reviews "))
        {
            let reviews = Box::pin(super::board_reviews::BoardReviews::start()).await;
            board_fixture["reviews"] = reviews.fixture().clone();
            Some(reviews)
        } else {
            None
        };
        let deliveries = if selected_board
            .iter()
            .any(|case| case.starts_with("Deliveries "))
        {
            let deliveries = Box::pin(super::board_deliveries::BoardDeliveries::start()).await;
            board_fixture["deliveries"] = deliveries.fixture().clone();
            Some(deliveries)
        } else {
            None
        };
        let verify = if selected_board
            .iter()
            .any(|case| case.starts_with("Verify "))
        {
            let verify = Box::pin(super::board_verify::BoardVerify::start(
                BOARD_HUMAN_PASSWORD,
            ))
            .await;
            board_fixture["verify"] = verify.fixture().clone();
            Some(verify)
        } else {
            None
        };
        let mut origins = vec![account_origin.as_str()];
        origins.extend(
            deliveries
                .as_ref()
                .map(super::board_deliveries::BoardDeliveries::origin),
        );
        origins.extend(
            reviews
                .as_ref()
                .map(super::board_reviews::BoardReviews::origin),
        );
        origins.extend(
            verify
                .as_ref()
                .map(super::board_verify::BoardVerify::origin),
        );

        let exact = exact_case_filter(&selected_board);
        let outcome = run_ui_vitest(UiVitestRequest {
            suite: ActiveUiSuite::Board,
            verify_origins: &origins,
            fixture: board_fixture,
            filter: Some(&exact),
            required_cases: &selected_board,
        })
        .await;
        if let Some(reviews) = reviews {
            let added_calls = if selected_board.contains(&REVIEW_ADDING_CASE) {
                ADDED_REVIEW_CALLS
            } else {
                0
            };
            // A failed journey may not have added its review.
            reviews
                .shutdown(outcome.is_ok().then_some(added_calls))
                .await;
        }
        if let Some(verify) = verify {
            verify.shutdown().await;
        }
        if let Some(deliveries) = deliveries {
            if outcome.is_ok() && selected_board.contains(&DELIVERY_RETRY_CASE) {
                deliveries.verify_retry().await;
            }
            deliveries.shutdown().await;
        }
        outcome
    };
    gate_task.abort();
    srv.shutdown().await.expect("account server shuts down");
    result.expect("Account UI journey passes");
    board_result.expect("Board investigation UI journey passes");
}

/// Record a different, known amount of accepted ingress for each source of
/// `tenant`, and return the bytes by source.
///
/// The amounts are whole GiB, so the few MiB other journeys write to the same
/// tenant do not change the one decimal place the console shows.
///
/// # Panics
/// Panics when the outbox does not take the usage.
async fn record_board_ingress(srv: &WyrdTestServer, tenant: wyrd_spec::DataTenantId) -> Value {
    use bifrost_oracle::usage::{UsageEmitter as _, UsageEntry, UsageSummary};

    let entries: Vec<UsageEntry> = wyrd_spec::usage::UsageSource::ALL
        .into_iter()
        .zip(2_u64..)
        .map(|(source, gib)| UsageEntry {
            accepted_at_micros: chrono::Utc::now().timestamp_micros(),
            source,
            bytes: gib << 30,
            rows: 1,
            objects: 0,
        })
        .collect();
    let recorded = entries
        .iter()
        .map(|entry| {
            let source = serde_json::to_value(entry.source).expect("a source encodes");
            (
                source.as_str().expect("a source is text").to_owned(),
                json!(entry.bytes),
            )
        })
        .collect();
    wyrd_server_outbox::usage::ScribeUsageEmitter::new(std::sync::Arc::clone(
        srv.state().bifrost.scribe_outbox(),
    ))
    .emit(
        tenant,
        uuid::Uuid::now_v7(),
        &UsageSummary {
            meter_version: wyrd_spec::usage::USAGE_METER_VERSION,
            entries,
        },
    )
    .await
    .expect("board ingress is recorded");
    Value::Object(recorded)
}

/// Serve `POST /age/{what}` on `listener`: move every live platform browser
/// session's proof (`proof`) or whole lifetime (`session`) into the past, so a
/// browser meets the server's real five-minute and expiry rules without
/// waiting for them. `POST /telemetry/{what}` withdraws (`off`) or gives back
/// (`on`) every platform grant's telemetry read, so a refusal is the server's
/// own. `POST /quota/{tenant}` puts a tenant at its plan's 5 GiB monthly
/// ingress as measured now. Loopback and test-only.
fn serve_platform_clock(listener: tokio::net::TcpListener, operator: wyrd_sql::OperatorPool) {
    async fn change(pool: sqlx::PgPool, statement: &'static str) -> axum::http::StatusCode {
        let changed = sqlx::query(statement)
            .execute(&pool)
            .await
            .expect("platform state changes");
        assert!(
            changed.rows_affected() > 0,
            "a platform row exists to change"
        );
        axum::http::StatusCode::NO_CONTENT
    }
    let pool = operator.pool().clone();
    let sessions = pool.clone();
    let age = move |axum::extract::Path(what): axum::extract::Path<String>| {
        let statement = match what.as_str() {
            "proof" => {
                "UPDATE platform.browser_sessions SET fresh_at = fresh_at - interval '6 minutes'"
            }
            "session" => {
                "UPDATE platform.browser_sessions
                    SET created_at = created_at - interval '9 hours',
                        last_active_at = last_active_at - interval '9 hours',
                        fresh_at = fresh_at - interval '9 hours',
                        idle_expires_at = idle_expires_at - interval '9 hours',
                        expires_at = expires_at - interval '9 hours'"
            }
            other => panic!("unknown platform clock step {other:?}"),
        };
        change(sessions, statement)
    };
    let telemetry = move |axum::extract::Path(what): axum::extract::Path<String>| {
        let statement = match what.as_str() {
            "off" => {
                "UPDATE platform.principal_grants SET permissions =
                    (SELECT COALESCE(jsonb_agg(held), '[]'::jsonb)
                       FROM jsonb_array_elements(permissions) held
                      WHERE held->>'resource' <> 'platform_telemetry')"
            }
            "on" => {
                "UPDATE platform.principal_grants SET permissions = permissions ||
                    '[{\"resource\": \"platform_telemetry\", \"action\": \"read\", \"scope\": \"all\"}]'::jsonb"
            }
            other => panic!("unknown telemetry grant step {other:?}"),
        };
        change(pool, statement)
    };
    let quota = move |axum::extract::Path(tenant): axum::extract::Path<DataTenantId>| async move {
        hold_at_plan(&operator, tenant).await;
        axum::http::StatusCode::NO_CONTENT
    };
    let app = axum::Router::new()
        .route("/quota/{tenant}", axum::routing::post(quota))
        .route("/age/{what}", axum::routing::post(age))
        .route("/telemetry/{what}", axum::routing::post(telemetry));
    tokio::spawn(async move { axum::serve(listener, app).await });
}

/// Grants `tenant` a plan of 5 GiB monthly ingress and 1 GiB storage, and
/// records 5 GiB of ingress this month, measured now.
///
/// # Panics
/// Panics when a write fails.
async fn hold_at_plan(operator: &wyrd_sql::OperatorPool, tenant: DataTenantId) {
    use wyrd_sql::queries::tenant_policies::{
        IngressBudgetWrite, ResourceWrite, operator_policy, sync_tenant_ingress_budget_usage,
        write_resources,
    };

    const GIB: u64 = 1 << 30;
    let now = chrono::Utc::now();
    let [(day, _), (month, _)] = [
        AccountingPeriod::CalendarDayUtc,
        AccountingPeriod::CalendarMonthUtc,
    ]
    .map(|period| period.bounds(now).expect("period bounds"));
    sync_tenant_ingress_budget_usage(
        operator,
        uuid::Uuid::now_v7(),
        &[IngressBudgetWrite {
            data_tenant_id: tenant.as_uuid(),
            period_kind: "calendar_month_utc",
            period_start: month,
            bytes: i64::try_from(5 * GIB).expect("fits"),
        }],
        day,
        month,
    )
    .await
    .expect("the month's ingress is recorded");
    let plan = serde_json::from_value(json!({
        "bifrost_ingress": {
            "period": "calendar_month_utc", "bytes": 5 * GIB, "on_exhaustion": "reject",
        },
        "object_storage": { "bytes": GIB, "on_exhaustion": "reject" },
    }))
    .expect("the plan decodes");
    let mut conn = operator
        .begin_platform_audited()
        .await
        .expect("an operator connection opens");
    let current = operator_policy(&mut conn, tenant)
        .await
        .expect("the policy reads")
        .expect("the tenant has a policy");
    write_resources(
        &mut conn,
        tenant,
        current.entry.revision,
        ResourceWrite::Plan(&plan),
    )
    .await
    .expect("the plan writes")
    .expect("the revision is current");
    conn.commit().await.expect("the plan commits");
}

/// The replicas [`fleet_backend`] answers for.
const FLEET: [&str; 2] = ["replica-a", "replica-b"];

/// The Prometheus matrix a registered panel query gets from [`FLEET`]: a
/// slow wave at each step, for the replica the query selects or for both. An
/// unsuccessful run's outcome names its replica, so a table shows whose
/// series it holds.
///
/// # Panics
/// Panics when the form is not a range query of a known metric.
fn fleet_answer(form: &BTreeMap<String, String>) -> Value {
    const GIB: f64 = 1_073_741_824.0;
    let query = form["query"].as_str();
    let [start, end, step] =
        ["start", "end", "step"].map(|key| form[key].parse::<i64>().expect("whole seconds"));
    let selected = query
        .split_once("replica=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(replica, _)| replica);
    let counted = query.contains("wyrd_verification_active_runs")
        || query.contains("bifrost_forge_active_tasks");
    let mut result = Vec::new();
    let mut add = |labels: Value, size: f64, sway: f64| {
        let phase = f64::from(u32::try_from(result.len()).expect("few series"));
        let values: Vec<Value> = (start..=end)
            .step_by(usize::try_from(step).expect("a positive step"))
            .map(|at| {
                let turn = f64::from(u32::try_from(at).expect("a current time")) / 2_400.0;
                let value = size * (1.0 + sway * (turn + phase).sin());
                // Runs and tasks are counted whole.
                let value = if counted { value.round() } else { value };
                json!([at, value.to_string()])
            })
            .collect();
        result.push(json!({ "metric": labels, "values": values }));
    };
    let by_replica = query.contains("by (replica");
    let replicas = FLEET
        .iter()
        .zip([1.0, 0.6])
        .filter(|(replica, _)| selected.is_none_or(|selected| selected == **replica));
    // A sum without a replica label covers the selected replicas alone.
    let whole: f64 = replicas.clone().map(|(_, share)| share).sum();
    // Series that keep one more label than the replica, by what they count.
    let dimension: Option<(&str, &[(&str, f64)])> = if query.contains("bifrost_gate_requests_total")
    {
        query
            .contains("operation")
            .then_some(("operation", &[("write", 42.0), ("query", 13.0)]))
    } else if query.contains("wyrd_gateway_requests_total") {
        query
            .contains("outcome")
            .then_some(("outcome", &[("succeeded", 21.0), ("failed", 1.5)]))
    } else {
        None
    };
    if query.contains("bifrost_scribe_active_memtable_bytes") {
        let peak = if query.contains("max_over_time") {
            1.6
        } else {
            1.0
        };
        for (pool, held) in [
            ("memtable", 1.4),
            ("immutable_memtable", 0.6),
            ("staging", 0.3),
            ("resources", 2.1),
        ] {
            add(json!({ "pool": pool }), held * peak * whole * GIB, 0.1);
        }
    } else if query.contains("bifrost_gate_rejections_total") {
        for (reason, count) in [("role_unavailable", 18.0), ("maintenance_failure", 4.0)] {
            add(json!({ "reason": reason }), count * whole, 0.0);
        }
    } else if query.contains("wyrd_gateway_provider_failures_total") {
        for (class, count) in [("upstream", 28.0), ("rejected", 11.0), ("credential", 3.0)] {
            add(json!({ "class": class }), count * whole, 0.0);
        }
    } else if query.contains("wyrd_verification_run_failures_total") {
        for (replica, share) in replicas {
            add(
                json!({ "outcome": format!("{replica}-errored") }),
                20.0 * share,
                0.0,
            );
        }
    } else if query.contains("result=\"refused\"") {
        add(json!({ "result": "refused" }), 0.4 * whole, 0.9);
    } else if query.contains("wyrd_verification_run_attempts_total") {
        add(json!({}), 3.0 * whole, 0.4);
    } else if query.contains("bifrost_forge_active_tasks") {
        add(json!({}), 2.0 * whole, 0.5);
    } else if let (Some((key, parts)), false) = (dimension, by_replica) {
        for (part, size) in parts {
            add(json!({ key: part }), size * whole, 0.3);
        }
    } else {
        for (replica, share) in replicas {
            if let Some((key, parts)) = dimension {
                for (part, size) in parts {
                    add(json!({ "replica": replica, key: part }), size * share, 0.3);
                }
            } else if query.contains("histogram_quantile") {
                for (quantile, seconds) in [("0.5", 0.08), ("0.95", 0.42)] {
                    if query.contains(&format!("\"quantile\", \"{quantile}\"")) {
                        add(
                            json!({ "replica": replica, "quantile": quantile }),
                            seconds * share,
                            0.3,
                        );
                    }
                }
            } else {
                let (size, sway) = if query.contains("(up{") {
                    (1.0, 0.0)
                } else if query.contains("kind=\"managed\"") {
                    (12.0 * GIB, 0.0)
                } else if query.contains("governed_used") {
                    (7.0 * GIB * share, 0.15)
                } else if query.contains("process_resident_memory_bytes") {
                    (9.0 * GIB * share, 0.1)
                } else if query.contains("process_cpu_seconds_total") {
                    (3.2 * share, 0.3)
                } else if query.contains("wyrd_verification_active_runs") {
                    (10.0 * share, 0.4)
                } else if query.contains("requests_total") {
                    (55.0 * share, 0.3)
                } else {
                    panic!("no registered panel asks {query}")
                };
                add(json!({ "replica": replica, "role": "all" }), size, sway);
            }
        }
        if query.contains("wyrd_verification_queue_depth") {
            add(json!({ "status": "queued" }), 6.0, 0.6);
        }
    }
    json!({ "status": "success", "data": { "resultType": "matrix", "result": result } })
}

/// Serve [`fleet_answer`] as a Prometheus HTTP API and return its base URL.
///
/// # Panics
/// Panics when the loopback listener cannot bind.
async fn fleet_backend() -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("the metrics backend binds");
    let address = listener.local_addr().expect("the backend has an address");
    let app = axum::Router::new().route(
        "/api/v1/query_range",
        axum::routing::post(
            |axum::extract::Form(form): axum::extract::Form<BTreeMap<String, String>>| async move {
                axum::Json(fleet_answer(&form))
            },
        ),
    );
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}/")
}

/// Customer work on `srv` that its own diagnostics record the timing of: six
/// SQL queries naming a customer value, and an exported application span
/// carrying it. Returns every value the platform must never show.
///
/// # Panics
/// Panics when the work is refused or the tenant does not hold its span.
async fn seed_customer_work(srv: &WyrdTestServer) -> Vec<String> {
    use wyrd_client::bifrost::BifrostOptions;
    use wyrd_client::config::ClientConfig;
    use wyrd_client::transport::config::{GrpcConfig, HttpConfig};
    use wyrd_client::{Bifrost, WyrdClient};

    const TEXT: &str = "zqcustomerprompt5521";
    const TRACE: &str = "c0570e4a11ce4c0dba5e5ca1ab1e0002";
    const SPAN: &str = "c0570e4a11ce0002";
    let server = srv.base_url().expect("bound server has a URL").to_owned();
    let tenant = srv.data_tenant_id();
    let key = srv
        .bootstrap_service_in_tenant(tenant, "diagnostics-customer", &["admin"])
        .await
        .expect("the customer service bootstraps")
        .api_key()
        .expect("the service has a key")
        .clone();
    let token = access_token(&server, key.expose_secret()).await;
    let started = chrono::Utc::now()
        .timestamp_nanos_opt()
        .expect("a current time");
    reqwest::Client::new()
        .post(format!("{server}/v1/traces"))
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .json(&json!({ "resourceSpans": [{
            "resource": { "attributes": [
                { "key": "service.name", "value": { "stringValue": "customer-app" } }
            ] },
            "scopeSpans": [{ "spans": [{
                "traceId": TRACE,
                "spanId": SPAN,
                "name": TEXT,
                "kind": 2,
                "startTimeUnixNano": started.to_string(),
                "endTimeUnixNano": (started + 90_000_000_000).to_string(),
                "attributes": [{ "key": "prompt", "value": { "stringValue": TEXT } }]
            }] }]
        }] }))
        .send()
        .await
        .expect("the trace route answers")
        .error_for_status()
        .expect("the customer span is accepted");
    srv.settle_bifrost_outbox().await.expect("the span settles");
    let held = srv
        .retained_span_records(
            tenant,
            "name",
            &format!("encode(trace_id, 'hex') = '{TRACE}'"),
        )
        .await
        .expect("the tenant reads its spans");
    assert_eq!(held, [[Some(TEXT.to_owned())]], "the tenant holds its span");

    let client = WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: server,
            ..HttpConfig::default()
        },
        grpc: GrpcConfig {
            endpoint: srv.grpc_url().expect("bound server has a gRPC URL"),
            ..GrpcConfig::default()
        },
        credential: Some(key.clone()),
        ..ClientConfig::default()
    })
    .expect("the customer client builds");
    let bifrost = Bifrost::connect_with(&client, BifrostOptions::default())
        .await
        .expect("the customer client connects");
    for _ in 0..6 {
        bifrost
            .sql(
                &format!("SELECT count(*) FROM bifrost.traces.spans WHERE name = '{TEXT}'"),
                &[],
            )
            .await
            .expect("the customer query answers");
    }
    srv.settle_bifrost_outbox()
        .await
        .expect("the diagnostics settle");
    vec![
        TEXT.to_owned(),
        "customer-app".to_owned(),
        TRACE.to_owned(),
        SPAN.to_owned(),
        token,
        key.expose_secret().to_owned(),
    ]
}

/// Embedded SPA platform console journey directly against one bound Rust
/// server, with Mailpit as the relay and one loopback provider standing in for
/// both the platform OIDC issuer and Google. That server collects no telemetry;
/// a second replica of the same deployment keeps its own traces and reads fleet
/// metrics from [`fleet_backend`].
///
/// # Panics
/// Panics when provisioning, server binding, or Vitest execution fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Chromium and Mailpit; run through mise run test:identity:ui"]
async fn platform_ui_journey() {
    let smtp = std::env::var("WYRD_TEST_MAILPIT_SMTP")
        .expect("WYRD_TEST_MAILPIT_SMTP is set by scripts/postgres/with-test-postgres.sh");
    let mail_api = std::env::var("WYRD_TEST_MAILPIT_API").expect("WYRD_TEST_MAILPIT_API is set");
    let (smtp_host, smtp_port) = smtp.rsplit_once(':').expect("Mailpit SMTP is host:port");
    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let grpc_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let origin = format!("http://{http_addr}");
    let google = format!("http://127.0.0.1:{}", free_port());
    let simulator = BillingSimulator::start().expect("the billing simulator starts");
    simulator.send_notices_to(Some(&origin));
    simulator.set_tax(Some("8"));
    let srv = WyrdTestServerBuilder::default()
        .with_bind_addrs_for_test(http_addr, grpc_addr)
        .with_public_url_for_test(&origin)
        .with_billing_for_test(&simulator)
        .with_social_endpoints_for_test(wyrd_server::config::SocialConfig {
            google_issuer: Some(google.clone()),
            ..Default::default()
        })
        .start_bound()
        .await
        .expect("server starts");
    let clock = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("the platform clock binds");
    let clock_url = format!(
        "http://{}",
        clock
            .local_addr()
            .expect("the platform clock has an address")
    );
    serve_platform_clock(clock, srv.operator_pool());
    let operator = operator_token(&srv, &origin).await;
    let observed_http = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let observed_grpc = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let observed_origin = format!("http://{observed_http}");
    let observed = Box::pin(
        srv.start_bound_replica(
            WyrdTestServerBuilder::default()
                .with_bind_addrs_for_test(observed_http, observed_grpc)
                .with_public_url_for_test(&observed_origin)
                .with_server_trace_self_collection_for_test()
                .with_platform_metrics_for_test(&fleet_backend().await, None),
        ),
    )
    .await
    .expect("the observed replica starts");
    let customer = seed_customer_work(&observed).await;
    let fixture = json!({
        "origin": origin,
        "operator": operator,
        "google": google,
        "clock": clock_url,
        "tenant": SSO_TENANT,
        "observed": { "origin": observed_origin, "customer": customer },
        "mail": {
            "host": smtp_host,
            "port": smtp_port.parse::<u16>().expect("Mailpit SMTP port"),
            "api": mail_api,
        },
    });
    let filter = std::env::var("WYRD_UI_FILTER")
        .ok()
        .filter(|value| !value.is_empty());
    let identity_family = identity_family();
    let selected = resolve_family_selection(&identity_family, PLATFORM_CASES, filter.as_deref())
        .expect("platform UI case selection is valid");
    let result = if selected.is_empty() {
        Ok(UiVitestOutcome {
            passed: Vec::new(),
            failed: Vec::new(),
            skipped: Vec::new(),
        })
    } else {
        let exact = exact_case_filter(&selected);
        run_ui_vitest(UiVitestRequest {
            suite: ActiveUiSuite::Platform,
            verify_origins: &[&origin, &observed_origin],
            fixture,
            filter: Some(&exact),
            required_cases: &selected,
        })
        .await
    };
    observed
        .shutdown()
        .await
        .expect("the observed replica shuts down");
    srv.shutdown().await.expect("server shuts down");
    result.expect("platform UI journey passes");
}

/// Embedded SPA onboarding journey directly against one bound Rust
/// `WyrdTestServer` with Mailpit, fake Google, and fake Siteverify. Zero BFF.
///
/// # Panics
/// Panics when setup fails, Mailpit is not provisioned, or Vitest fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Mailpit and embedded SPA; run via `mise run test:identity:ui`"]
async fn onboarding_ui_journey() {
    let smtp = std::env::var("WYRD_TEST_MAILPIT_SMTP")
        .expect("WYRD_TEST_MAILPIT_SMTP is set by scripts/postgres/with-test-postgres.sh");
    let mail_api = std::env::var("WYRD_TEST_MAILPIT_API").expect("WYRD_TEST_MAILPIT_API is set");
    let (smtp_host, smtp_port) = smtp.rsplit_once(':').expect("Mailpit SMTP is host:port");
    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let grpc_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let origin = format!("http://{http_addr}");
    let google = format!("http://127.0.0.1:{}", free_port());
    let siteverify = format!("http://127.0.0.1:{}/siteverify", free_port());
    let srv = WyrdTestServerBuilder::default()
        .with_bind_addrs_for_test(http_addr, grpc_addr)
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
    let fixture = json!({
        "origin": origin,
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
    let filter = std::env::var("WYRD_UI_FILTER")
        .ok()
        .filter(|value| !value.is_empty());
    let identity_family = identity_family();
    let selected = resolve_family_selection(&identity_family, ONBOARDING_CASES, filter.as_deref())
        .expect("onboarding UI case selection is valid");
    let result = if selected.is_empty() {
        Ok(UiVitestOutcome {
            passed: Vec::new(),
            failed: Vec::new(),
            skipped: Vec::new(),
        })
    } else {
        let exact = exact_case_filter(&selected);
        run_ui_vitest(UiVitestRequest {
            suite: ActiveUiSuite::Onboarding,
            verify_origins: &[&origin],
            fixture,
            filter: Some(&exact),
            required_cases: &selected,
        })
        .await
    };
    srv.shutdown().await.expect("server shuts down");
    result.expect("onboarding UI journey passes");
}

/// One HTTP answer a [`ContainerBrowser`] observed, redirects unfollowed.
struct Visit {
    status: reqwest::StatusCode,
    location: Option<String>,
    content_type: String,
    set_cookies: Vec<String>,
    body: String,
}

/// Direct HTTP cookie jar targeting the official container image's Rust origin.
struct ContainerBrowser {
    client: reqwest::Client,
    origin: String,
    cookies: BTreeMap<String, String>,
}

impl ContainerBrowser {
    fn new(origin: &str) -> Self {
        Self {
            client: journey_http_client(false),
            origin: origin.to_owned(),
            cookies: BTreeMap::new(),
        }
    }

    async fn go(&mut self, path: &str, json_body: Option<Value>, origin: Option<&str>) -> Visit {
        let url = format!("{}{path}", self.origin);
        let mut request = match json_body {
            Some(body) => self
                .client
                .post(&url)
                .header("origin", origin.unwrap_or(&self.origin))
                .json(&body),
            None => self.client.get(&url),
        };
        if !self.cookies.is_empty() {
            let jar = self
                .cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; ");
            request = request.header("cookie", jar);
        }
        let response = request.send().await.expect("container server answers");
        let status = response.status();
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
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
        let body = response.text().await.unwrap_or_default();
        Visit {
            status,
            location,
            content_type,
            set_cookies,
            body,
        }
    }
}

/// Run a `docker` command and assert success.
fn docker_ok(args: &[&str]) {
    let status = Command::new("docker")
        .args(args)
        .stdout(Stdio::null())
        .status()
        .expect("docker runs");
    assert!(status.success(), "docker {args:?}: {status}");
}

/// Recreate the test-only provider forwarder container sharing `app`'s network
/// stack after `app` restarts.
fn recreate_forwarder(app: &str, forwarder: &str, forwarder_image: &str, forwarder_script: &str) {
    let _ = Command::new("docker")
        .args(["rm", "-f", forwarder])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    docker_ok(&[
        "run",
        "-d",
        "--name",
        forwarder,
        "--network",
        &format!("container:{app}"),
        forwarder_image,
        "node",
        "-e",
        forwarder_script,
    ]);
}

/// Wait until the restarted container is ready at `origin`.
async fn wait_container_ready(origin: &str) {
    let client = journey_http_client(true);
    for _ in 0..180 {
        if client
            .get(format!("{origin}/readyz"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("the restarted app never became ready at {origin}");
}

/// Real provider sign-in directly against the official container image's
/// single Rust `wyrd-server` process (no NGINX, no Node BFF).
///
/// # Panics
/// Panics when the fixture is missing or any verification step fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the official image; run via `mise run test:identity:ui:container`"]
async fn production_ui_container_journey() {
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
    let forwarder_image = field("forwarder_image");
    let forwarder_script = field("forwarder_script");
    let expected_image = field("image");

    let running_image = |container: &str| {
        let output = Command::new("docker")
            .args(["inspect", "-f", "{{.Image}}", container])
            .output()
            .expect("docker inspect image");
        assert!(
            output.status.success(),
            "docker inspect failed for {container}"
        );
        String::from_utf8(output.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    };
    assert_eq!(
        running_image(&app),
        expected_image,
        "app container must run pinned image"
    );

    // 1. Embedded SPA HTML and hashed asset serve directly from Rust.
    verify_embedded_spa_entry(&origin)
        .await
        .expect("container serves embedded SPA entry and script");

    let host = origin
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .to_owned();
    activate_connection(
        &origin,
        &host,
        "acme",
        &admin_key,
        keycloak_connection(),
        KEYCLOAK_ALICE,
    )
    .await;

    let mut browser = ContainerBrowser::new(&origin);

    // 2. Direct SPA routes serve HTML; `/platform` and `/platform/ui` serve HTML while `/platform/tenants` stays JSON 401.
    for spa_path in ["/t/acme", "/t/acme/login", "/platform", "/platform/ui"] {
        let doc = browser.go(spa_path, None, None).await;
        assert_eq!(doc.status, reqwest::StatusCode::OK, "{spa_path}");
        assert!(
            doc.content_type.starts_with("text/html"),
            "{spa_path} content-type: {}",
            doc.content_type
        );
    }
    let platform_api = browser.go("/platform/tenants", None, None).await;
    assert_eq!(platform_api.status, reqwest::StatusCode::UNAUTHORIZED);
    assert!(
        !platform_api.content_type.starts_with("text/html"),
        "platform API must never fall through to HTML"
    );

    // 3. Begin real Keycloak SSO via Rust `/auth/browser/login` and complete `/auth/callback`.
    let methods = browser
        .go("/auth/browser/methods?tenant=acme", None, None)
        .await;
    assert_eq!(methods.status, reqwest::StatusCode::OK);
    let methods_json: Value = serde_json::from_str(&methods.body).expect("methods json");
    assert_eq!(methods_json["company_sso"], true, "{methods_json}");

    let begun = browser
        .go(
            "/auth/browser/login",
            Some(json!({ "tenant": "acme" })),
            None,
        )
        .await;
    assert_eq!(begun.status, reqwest::StatusCode::OK, "{}", begun.body);
    let begun_json: Value = serde_json::from_str(&begun.body).expect("login json");
    let authorization: reqwest::Url = begun_json["authorization_url"]
        .as_str()
        .expect("authorization_url")
        .parse()
        .expect("provider URL parses");
    assert!(authorization.as_str().starts_with(&keycloak_issuer()));
    assert!(
        begun
            .set_cookies
            .iter()
            .any(|raw| raw.starts_with("wyrd_login=") && raw.contains("Path=/auth/callback")),
        "wyrd_login must be scoped to /auth/callback: {:?}",
        begun.set_cookies
    );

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
        .expect("wyrd_session_acme set")
        .clone();

    // Callback is one-use.
    let replay = browser.go(&completion, None, None).await;
    assert_eq!(replay.status, reqwest::StatusCode::BAD_REQUEST);
    assert!(replay.body.contains("WYRD_AUTH_400_INVALID_STATE"));
    assert!(replay.set_cookies.is_empty());

    // Session works on `/auth/browser/session` and `/v1/tenants/acme/identity/oidc/connections` without leaking cookie.
    let session_view = browser
        .go("/auth/browser/session?tenant=acme", None, None)
        .await;
    assert_eq!(session_view.status, reqwest::StatusCode::OK);
    assert!(!session_view.body.contains(&session));
    let connections = browser
        .go("/v1/tenants/acme/identity/oidc/connections", None, None)
        .await;
    assert_eq!(
        connections.status,
        reqwest::StatusCode::OK,
        "{}",
        connections.body
    );
    assert!(connections.body.contains(&keycloak_issuer()));

    // Foreign-origin mutation refused with 403 WYRD_AUTH_403_ORIGIN_REFUSED before session mutation.
    let refused = browser
        .go(
            "/auth/browser/logout",
            Some(json!({ "tenant": "acme" })),
            Some("http://evil.test"),
        )
        .await;
    assert_eq!(refused.status, reqwest::StatusCode::FORBIDDEN);
    assert!(refused.body.contains("WYRD_AUTH_403_ORIGIN_REFUSED"));

    // 4. Stop test-only forwarder before app restart, restart app, recreate forwarder,
    //    recheck pinned image, readiness, discovery issuers, persisted session, and fresh login.
    docker_ok(&["rm", "-f", &forwarder]);
    docker_ok(&["restart", &app]);
    assert_eq!(
        running_image(&app),
        expected_image,
        "restarted app container must keep the exact same immutable image ID"
    );
    recreate_forwarder(&app, &forwarder, &forwarder_image, &forwarder_script);
    wait_container_ready(&origin).await;

    // Recheck both provider discovery issuers through the recreated forwarder.
    let kc = keycloak_issuer();
    let dex = dex_issuer();
    let check_js = format!(
        "Promise.all([\
          fetch('{kc}/.well-known/openid-configuration').then(r => r.json()).then(j => {{ if (j.issuer !== '{kc}') process.exit(2); }}),\
          fetch('{dex}/.well-known/openid-configuration').then(r => r.json()).then(j => {{ if (j.issuer !== '{dex}') process.exit(3); }})\
        ]).catch(() => process.exit(1));"
    );
    let mut issuers_ok = false;
    for _ in 0..30 {
        let ok = Command::new("docker")
            .args(["exec", &forwarder, "node", "-e", &check_js])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            issuers_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(
        issuers_ok,
        "provider discovery issuers failed after restart"
    );

    let after_restart = browser
        .go("/auth/browser/session?tenant=acme", None, None)
        .await;
    assert_eq!(
        after_restart.status,
        reqwest::StatusCode::OK,
        "{}",
        after_restart.body
    );

    // Fresh login in a clean browser after restart proves provider reachability & login flow.
    let mut fresh = ContainerBrowser::new(&origin);
    let fresh_begun = fresh
        .go(
            "/auth/browser/login",
            Some(json!({ "tenant": "acme" })),
            None,
        )
        .await;
    assert_eq!(
        fresh_begun.status,
        reqwest::StatusCode::OK,
        "{}",
        fresh_begun.body
    );
    let fresh_auth: reqwest::Url = serde_json::from_str::<Value>(&fresh_begun.body)
        .expect("fresh login json")["authorization_url"]
        .as_str()
        .expect("fresh authorization_url")
        .parse()
        .expect("fresh url");
    let fresh_returned =
        provider_sign_in(&fresh_auth, KEYCLOAK_ALICE.0, KEYCLOAK_ALICE.1, &callback).await;
    let fresh_done = fresh
        .go(
            &format!(
                "/auth/callback?{}",
                fresh_returned.query().unwrap_or_default()
            ),
            None,
            None,
        )
        .await;
    assert_eq!(
        fresh_done.status,
        reqwest::StatusCode::SEE_OTHER,
        "{}",
        fresh_done.body
    );
    let fresh_session = fresh
        .go("/auth/browser/session?tenant=acme", None, None)
        .await;
    assert_eq!(fresh_session.status, reqwest::StatusCode::OK);
    let fresh_refused = fresh
        .go(
            "/auth/browser/logout",
            Some(json!({ "tenant": "acme" })),
            Some("http://evil.test"),
        )
        .await;
    assert_eq!(fresh_refused.status, reqwest::StatusCode::FORBIDDEN);
    let fresh_logout = fresh
        .go(
            "/auth/browser/logout",
            Some(json!({ "tenant": "acme" })),
            None,
        )
        .await;
    assert_eq!(fresh_logout.status, reqwest::StatusCode::NO_CONTENT);

    // 5. Logout revokes session and clears cookie.
    let logout = browser
        .go(
            "/auth/browser/logout",
            Some(json!({ "tenant": "acme" })),
            None,
        )
        .await;
    assert_eq!(logout.status, reqwest::StatusCode::NO_CONTENT);
    assert!(!browser.cookies.contains_key("wyrd_session_acme"));
    browser
        .cookies
        .insert("wyrd_session_acme".to_owned(), session);
    let ended = browser
        .go("/auth/browser/session?tenant=acme", None, None)
        .await;
    assert_eq!(ended.status, reqwest::StatusCode::UNAUTHORIZED);
    assert!(!browser.cookies.contains_key("wyrd_session_acme"));
}

#[cfg(test)]
mod launcher_tests {
    use super::*;

    #[test]
    fn launcher_rejects_unknown_board_suite() {
        let err = parse_board_suite(Some("board")).expect_err("retired board suite must fail");
        assert!(err.contains("board"), "{err}");
        let err2 = parse_board_suite(Some("bogus")).expect_err("unknown suite must fail");
        assert!(err2.contains("bogus"), "{err2}");
        assert_eq!(
            parse_board_suite(None).expect("default suite"),
            BoardSuiteSelection::Core
        );
        assert_eq!(
            parse_board_suite(Some("providers")).expect("providers suite"),
            BoardSuiteSelection::Providers
        );
    }

    #[test]
    fn launcher_rejects_zero_skipped_and_missing_required_cases() {
        let zero = json!({ "testResults": [{ "assertionResults": [] }] });
        let zero_err = verify_vitest_report(&zero, true, "tests/account.integration.test.ts", &[])
            .expect_err("zero tests must fail");
        assert!(zero_err.contains("0 passed tests"), "{zero_err}");

        let skipped_only = json!({
            "testResults": [{
                "assertionResults": [{ "title": "case-a", "status": "skipped" }]
            }]
        });
        let skip_err = verify_vitest_report(
            &skipped_only,
            true,
            "tests/account.integration.test.ts",
            &[],
        )
        .expect_err("skipped-only must fail");
        assert!(skip_err.contains("0 passed tests"), "{skip_err}");

        let partial = json!({
            "testResults": [{
                "assertionResults": [{ "title": "case-a", "status": "passed" }]
            }]
        });
        let missing_err = verify_vitest_report(
            &partial,
            true,
            "tests/account.integration.test.ts",
            &["case-a", "case-b"],
        )
        .expect_err("missing required case must fail");
        assert!(missing_err.contains("case-b"), "{missing_err}");
        let mixed_skip = json!({
            "testResults": [{
                "assertionResults": [
                    { "title": "case-a", "status": "passed" },
                    { "title": "case-b", "status": "skipped" }
                ]
            }]
        });
        let mixed_err = verify_vitest_report(
            &mixed_skip,
            true,
            "tests/account.integration.test.ts",
            &["case-a", "case-b"],
        )
        .expect_err("skipped required case alongside passing case must fail");
        assert!(mixed_err.contains("case-b"), "{mixed_err}");
    }

    #[test]
    fn launcher_resolves_single_file_family_filters_and_rejects_unmatched_or_invalid() {
        let family = identity_family();

        // Unfiltered onboarding requires all 11 active cases.
        let all_onboarding =
            resolve_family_selection(&family, ONBOARDING_CASES, None).expect("unfiltered");
        assert_eq!(all_onboarding.len(), 11);

        // Single-file family filter matching only an onboarding case skips production-auth cleanly.
        let prod_for_onboard =
            resolve_family_selection(&family, PRODUCTION_AUTH_CASES, Some("Google proof"))
                .expect("valid single-file family filter skips unrelated sibling");
        assert!(prod_for_onboard.is_empty());
        let onboard_matched =
            resolve_family_selection(&family, ONBOARDING_CASES, Some("Google proof"))
                .expect("matching file selects exact cases");
        assert_eq!(onboard_matched.len(), 2);

        // Unmatched filter across the whole family fails closed.
        let unmatched =
            resolve_family_selection(&family, ONBOARDING_CASES, Some("nonexistent-case"))
                .expect_err("unmatched family filter must fail");
        assert!(unmatched.contains("matched 0 active cases"), "{unmatched}");

        // Invalid regex fails closed.
        let invalid = resolve_family_selection(&family, ONBOARDING_CASES, Some("[unclosed"))
            .expect_err("invalid regex must fail");
        assert!(
            invalid.contains("invalid UI case filter regex"),
            "{invalid}"
        );

        // Simultaneous Board and Identity env filters never cross-interfere:
        // `Providers` belongs to the Identity family (`WYRD_UI_FILTER`), so
        // an unrelated `WYRD_UI_BOARD_FILTER` cannot suppress `^Provider login`.
        let providers_filter = family_filter_for_board_selection(
            BoardSuiteSelection::Providers,
            Some("Google proof"),
            Some("^Provider login"),
        );
        assert_eq!(providers_filter.as_deref(), Some("^Provider login"));
        let provider_matched =
            resolve_family_selection(&family, ACCOUNT_PROVIDER_CASES, providers_filter.as_deref())
                .expect("Providers selection uses WYRD_UI_FILTER");
        assert_eq!(
            provider_matched,
            vec![
                "Provider login verifies advertised order, mandatory SSO, real completion redirect, and sibling broadcast"
            ]
        );

        let core_filter = family_filter_for_board_selection(
            BoardSuiteSelection::Core,
            Some("^Workspace shell"),
            Some("^Provider login"),
        );
        assert_eq!(core_filter.as_deref(), Some("^Workspace shell"));
    }

    #[test]
    fn launcher_rejects_absent_provider_prerequisites() {
        let err = require_provider_env(
            None,
            Some("http://mail".into()),
            Some("kc".into()),
            Some("dex".into()),
        )
        .expect_err("missing mailpit smtp must fail");
        assert!(err.contains("WYRD_TEST_MAILPIT_SMTP"), "{err}");

        let err2 = require_provider_env(
            Some("127.0.0.1:1025".into()),
            Some("http://mail".into()),
            None,
            Some("dex".into()),
        )
        .expect_err("missing keycloak must fail");
        assert!(err2.contains("WYRD_KEYCLOAK_ISSUER"), "{err2}");
    }
}
