//! `dev-github`: the loopback GitHub App `mise run dev:full` runs when no
//! real App is configured, so the stack reviews a pull request with no
//! external GitHub credentials.
//!
//! `dev-github <checkout> <base> <head> <env-file> <credentials>` serves
//! [`GithubAppMock`] on `127.0.0.1:8090` with one installation selecting
//! `bohmian-ai/wyrd-example-py`, whose `main` is commit `<base>` and whose
//! open pull request #1 goes from `main` to `<head>`, every tree, blob and
//! comparison read from the git `<checkout>`. It writes the server's
//! `WYRD_GITHUB_*` settings to `<env-file>` for the server to start with,
//! then waits for `http://127.0.0.1:8080` to be ready with a tenant key newer
//! than its own start in `<credentials>`, and connects tenant `dev` through
//! the App's install page with that key, as an administrator's browser
//! would. It then serves until stopped; everything after the connection,
//! from registering the Repository to reviewing the pull request, is the
//! ordinary server and SDK path.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use wyrd_testing::github::{GithubAppMock, GithubBrowser, PullRequest};

/// Port the mock serves on; `dev:full`'s server is configured before it starts.
const PORT: u16 = 8090;
/// Default public development origin when `WYRD_PUBLIC_URL` is unset, matching `mise.toml`.
const DEFAULT_PUBLIC_URL: &str = "http://localhost:8080";
/// Loopback bind address for readiness polling.
const READY_BASE: &str = "http://127.0.0.1:8080";

/// Resolve the single public origin from `WYRD_PUBLIC_URL` (trimmed of trailing
/// slashes), falling back to [`DEFAULT_PUBLIC_URL`].
fn public_url() -> String {
    std::env::var("WYRD_PUBLIC_URL")
        .ok()
        .map(|raw| raw.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_PUBLIC_URL.to_owned())
}
/// The development tenant.
const TENANT: &str = "dev";
/// The one installation, user and repository the App knows.
const INSTALLATION: u64 = 1;
/// Provider id of the demo repository.
const REPOSITORY: u64 = 1;
/// `owner/name` of the demo repository, as `scripts/dev/review_repository.py` expects.
const FULL_NAME: &str = "bohmian-ai/wyrd-example-py";
/// The GitHub user who installs the App.
const LOGIN: &str = "development";
/// The pull request number the stack reviews.
const PULL_REQUEST: u64 = 1;
/// Its title: the `[wyrd-demo-fail]` prefix makes MockServer's scripted
/// reviewer report one high finding, so the report has a finding to judge.
const TITLE: &str = "[wyrd-demo-fail] Review pull requests with the canonical eight-sweep pipeline";

/// Every failure the binary reports before exiting 1.
type Failure = Box<dyn std::error::Error>;

/// The demo repository as git holds it, served through the mock.
struct DemoRepository {
    /// The mock serving it.
    mock: GithubAppMock,
    /// The git checkout every object is read from.
    checkout: PathBuf,
}

impl DemoRepository {
    /// The bytes git prints for `args` in the checkout.
    ///
    /// # Errors
    /// Returns the failure when git cannot run or exits non-zero.
    fn git(&self, args: &[&str]) -> Result<Vec<u8>, Failure> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.checkout)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(output.stdout)
    }

    /// `git` output as trimmed text.
    ///
    /// # Errors
    /// As [`Self::git`], or when the output is not UTF-8.
    fn text(&self, args: &[&str]) -> Result<String, Failure> {
        Ok(String::from_utf8(self.git(args)?)?.trim().to_owned())
    }

    /// `commit`'s committer date in UTC, as GitHub writes it (`…Z`).
    ///
    /// # Errors
    /// As [`Self::text`].
    fn date(&self, commit: &str) -> Result<String, Failure> {
        let output = Command::new("git")
            .env("TZ", "UTC")
            .arg("-C")
            .arg(&self.checkout)
            .args([
                "show",
                "-s",
                "--date=format-local:%Y-%m-%dT%H:%M:%SZ",
                "--format=%cd",
                commit,
            ])
            .output()?;
        if !output.status.success() {
            return Err(format!("git show {commit} failed").into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    /// Serve `value` as JSON at repository `path`.
    fn json(&self, path: &str, value: &Value) {
        self.mock.serve_repository(
            REPOSITORY,
            path,
            StatusCode::OK,
            value.to_string().into_bytes(),
        );
    }

    /// Serve `commit`, its recursive tree and every blob in it.
    ///
    /// # Errors
    /// As [`Self::git`].
    fn commit(&self, commit: &str) -> Result<(), Failure> {
        let tree = self.text(&["rev-parse", &format!("{commit}^{{tree}}")])?;
        let date = self.date(commit)?;
        self.json(
            &format!("/git/commits/{commit}"),
            &json!({"sha": commit, "tree": {"sha": tree}, "committer": {"date": date}}),
        );
        let listing = self.text(&["ls-tree", "-r", "-l", commit])?;
        let mut entries = Vec::new();
        for line in listing.lines() {
            // `<mode> blob <sha> <size>\t<path>`
            let (meta, path) = line.split_once('\t').ok_or("unexpected ls-tree line")?;
            let fields: Vec<&str> = meta.split_whitespace().collect();
            let [mode, "blob", sha, size] = fields[..] else {
                continue;
            };
            self.mock.serve_repository(
                REPOSITORY,
                &format!("/git/blobs/{sha}"),
                StatusCode::OK,
                self.git(&["cat-file", "blob", sha])?,
            );
            entries.push(json!({"path": path, "mode": mode, "type": "blob", "sha": sha, "size": size.parse::<u64>()?}));
        }
        self.json(
            &format!("/git/trees/{tree}?recursive=1"),
            &json!({"sha": tree, "truncated": false, "tree": entries}),
        );
        Ok(())
    }

    /// Serve the repository with `main` at `base`, the comparison
    /// `base...head`, and pull request #1 from `head` into `main`.
    ///
    /// # Errors
    /// As [`Self::git`], or when the diff names a change GitHub would not.
    fn serve(&self, base: &str, head: &str) -> Result<(), Failure> {
        self.json(
            "",
            &json!({"id": REPOSITORY, "full_name": FULL_NAME, "default_branch": "main", "private": false}),
        );
        self.json(
            "/pulls?state=closed&base=main&sort=updated&direction=desc&per_page=100&page=1",
            &json!([]),
        );
        let base_tree = self.text(&["rev-parse", &format!("{base}^{{tree}}")])?;
        let base_date = self.date(base)?;
        self.json(
            "/branches/main",
            &json!({"name": "main", "commit": {"sha": base, "commit": {
                "tree": {"sha": base_tree}, "committer": {"date": base_date}}}}),
        );
        self.commit(base)?;
        self.commit(head)?;
        let mut files = Vec::new();
        for line in self
            .text(&["diff", "--no-renames", "--name-status", base, head])?
            .lines()
        {
            let (status, path) = line.split_once('\t').ok_or("unexpected diff line")?;
            let (status, side) = match status {
                "A" => ("added", head),
                "M" => ("modified", head),
                "D" => ("removed", base),
                other => return Err(format!("unexpected diff status {other}").into()),
            };
            let sha = self.text(&["rev-parse", &format!("{side}:{path}")])?;
            let diff = String::from_utf8(self.git(&["diff", base, head, "--", path])?)?;
            // GitHub's `patch` is the hunks alone, without git's file header.
            let patch = diff
                .find("\n@@")
                .map_or("", |start| &diff[start + 1..])
                .trim_end();
            files.push(json!({"filename": path, "status": status, "sha": sha, "patch": patch}));
        }
        self.json(
            &format!("/compare/{base}...{head}"),
            &json!({"status": "ahead", "base_commit": {"sha": base},
                    "merge_base_commit": {"sha": base},
                    "commits": [{"sha": head}], "files": files}),
        );
        let mut pull_request = PullRequest::open(REPOSITORY, base, head);
        TITLE.clone_into(&mut pull_request.title);
        "review-pipeline".clone_into(&mut pull_request.head_ref);
        self.mock
            .set_pull_request(REPOSITORY, PULL_REQUEST, pull_request);
        Ok(())
    }
}

/// Write the server's settings for `mock` to `path` as shell exports.
///
/// # Errors
/// Returns the failure when the file cannot be written.
fn write_env(mock: &GithubAppMock, public_url: &str, path: &Path) -> Result<(), Failure> {
    let config = mock.server_config();
    let values = [
        ("WYRD_GITHUB_APP_ID", config.app_id.map(|id| id.to_string())),
        ("WYRD_GITHUB_APP_SLUG", config.slug),
        ("WYRD_GITHUB_WEB_ORIGIN", config.web_origin),
        ("WYRD_GITHUB_API_ORIGIN", config.api_origin),
        ("WYRD_GITHUB_PUBLIC_URL", Some(public_url.to_owned())),
        ("WYRD_GITHUB_OAUTH_CLIENT_ID", config.oauth_client_id),
        (
            "WYRD_GITHUB_APP_PRIVATE_KEY_PEM",
            config.private_key.map(|key| key.expose_secret().to_owned()),
        ),
        (
            "WYRD_GITHUB_WEBHOOK_SECRET",
            config
                .webhook_secret
                .map(|key| key.expose_secret().to_owned()),
        ),
        (
            "WYRD_GITHUB_OAUTH_CLIENT_SECRET",
            config
                .oauth_client_secret
                .map(|key| key.expose_secret().to_owned()),
        ),
    ];
    let exports: String = values
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| format!("export {name}='{value}'\n")))
        .collect();
    let partial = path.with_extension("partial");
    std::fs::write(&partial, exports)?;
    std::fs::rename(partial, path)?;
    Ok(())
}

/// The tenant key in `credentials` once the server is ready and the file is
/// newer than `since`, as `dev-server.sh` writes it after setup.
///
/// # Errors
/// Returns the failure when the HTTP client cannot be built.
async fn ready_key(credentials: &Path, since: SystemTime) -> Result<String, Failure> {
    let http = reqwest::Client::new();
    loop {
        let fresh = std::fs::metadata(credentials)
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| modified > since);
        let ready = http
            .get(format!("{READY_BASE}/readyz"))
            .send()
            .await
            .is_ok_and(|answer| answer.status().is_success());
        if fresh && ready {
            let key = std::fs::read_to_string(credentials)?
                .lines()
                .find_map(|line| line.strip_prefix("api_key = \""))
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_owned);
            if let Some(key) = key {
                return Ok(key);
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Serve the App, connect tenant `dev` and serve until stopped.
///
/// # Errors
/// Returns the failure of any step.
async fn run(arguments: &[String]) -> Result<(), Failure> {
    let [checkout, base, head, env_file, credentials] = arguments else {
        return Err("usage: dev-github <checkout> <base> <head> <env-file> <credentials>".into());
    };
    let started = SystemTime::now();
    let mock = GithubAppMock::start_on(PORT)?;
    mock.add_installation(INSTALLATION, &[(REPOSITORY, FULL_NAME)]);
    mock.add_user(LOGIN, &[INSTALLATION]);
    mock.sign_in(LOGIN);
    mock.install_target(INSTALLATION);
    let public = public_url();
    mock.set_public_url(&public);
    DemoRepository {
        mock: mock.clone(),
        checkout: PathBuf::from(checkout),
    }
    .serve(base, head)?;
    write_env(&mock, &public, Path::new(env_file))?;
    println!(
        "github       local App at {} serving {FULL_NAME} pull request #{PULL_REQUEST} ({base:.7}...{head:.7}); scripted, not github.com",
        mock.origin()
    );
    let _key = ready_key(Path::new(credentials), started).await?;
    let mut browser =
        GithubBrowser::sign_in_password(&public, TENANT, "development", "development-local")
            .await?;
    let answer = browser
        .open(&format!(
            "{}apps/{}/installations/new",
            mock.origin(),
            wyrd_testing::github::APP_SLUG
        ))
        .await?;
    if answer.status != 200 {
        return Err(format!(
            "connecting tenant {TENANT} answered {}: {}",
            answer.status, answer.body
        )
        .into());
    }
    println!(
        "github       connected tenant {TENANT} to the local App's installation {INSTALLATION}"
    );
    std::future::pending::<()>().await;
    Ok(())
}

/// Run [`run`] on the shared Wyrd runtime the mock serves on.
fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match wyrd_runtime::runtime().block_on(run(&arguments)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("github       FAILED: {error}");
            ExitCode::FAILURE
        }
    }
}
