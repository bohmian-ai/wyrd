//! The deployment GitHub App's provider protocol.
//!
//! [`GithubApp`] holds the validated operator configuration and performs
//! every GitHub request Wyrd makes: the user OAuth code exchange, the user's
//! installation and repository access, the App's own installation record
//! (authenticated with an RS256 App JWT), narrowed installation access
//! tokens, an installation's current pull request state, and the App's
//! webhook delivery log and redelivery. Each request goes through the deployment's [`ScreenedHttp`] with
//! a bounded body, and no token or key is logged or returned in an error.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bohmian_code_review_pipeline::{
    BoxFuture, GitHubClient, GitHubHost, HttpBody, HttpRequest, HttpResponse, HttpTransport,
    InstallationToken, RequestLimits, TransportError,
};
use jsonwebtoken::{Algorithm, Header};
use reqwest::{Method, RequestBuilder, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;
use wyrd_auth_oidc::{ScreenedHttp, read_bounded_body};
use wyrd_spec::error::WyrdError;
use wyrd_spec::github_connection::GithubRepositoryAccess;
use wyrd_spec::ids::TenantSlug;

use super::review_cache::{CodeReviewMetadata, CodeReviewObjects};
use crate::config::GithubAppSettings;

/// GitHub REST API version every request pins.
const API_VERSION: &str = "2022-11-28";

/// Page size of every listed GitHub collection.
const PAGE_SIZE: usize = 100;

/// Pages read from one listed collection.
// ponytail: 50 pages (5,000 entries) per list; page further if a tenant's
// installation selection outgrows it.
const MAX_PAGES: usize = 50;

/// The App's installation as GitHub reports it to the App itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AppInstallation {
    /// Installation id.
    pub(crate) id: u64,
    /// Whether GitHub suspended it.
    pub(crate) suspended: bool,
}

/// `GET /app/installations/{id}` body, as far as Wyrd reads it.
#[derive(Deserialize)]
struct InstallationBody {
    /// Installation id.
    id: u64,
    /// App the installation belongs to.
    app_id: u64,
    /// Suspension instant, when suspended.
    suspended_at: Option<String>,
}

/// `GET /user/installations` page.
#[derive(Deserialize)]
struct UserInstallationsPage {
    /// Total across pages.
    total_count: usize,
    /// This page.
    installations: Vec<InstallationBody>,
}

/// One repository as GitHub lists it.
#[derive(Deserialize)]
struct RepositoryBody {
    /// Stable repository id.
    id: u64,
    /// `owner/name`.
    full_name: String,
}

/// `GET /user/installations/{id}/repositories` page.
#[derive(Deserialize)]
struct RepositoriesPage {
    /// Total across pages.
    total_count: usize,
    /// This page.
    repositories: Vec<RepositoryBody>,
}

/// OAuth token endpoint body: a token or an error, both with status 200.
#[derive(Deserialize)]
struct TokenBody {
    /// User access token on success.
    access_token: Option<String>,
}

/// Installation access token body.
#[derive(Deserialize)]
struct InstallationTokenBody {
    /// The token.
    token: String,
}

/// One side of a pull request as GitHub reports it.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PullRequestSide {
    /// Branch name.
    #[serde(rename = "ref")]
    pub(crate) ref_name: String,
    /// Commit SHA.
    pub(crate) sha: String,
    /// The side's repository; `None` once a fork is deleted.
    pub(crate) repo: Option<PullRequestRepository>,
}

/// A pull request side's repository.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PullRequestRepository {
    /// Stable repository id.
    pub(crate) id: u64,
    /// The repository's current `owner/name`; GitHub omits it for a
    /// deleted fork.
    #[serde(default)]
    pub(crate) full_name: Option<String>,
}

/// `GET /repositories/{id}/pulls/{number}` body, as far as Wyrd reads it:
/// GitHub's current state of the pull request.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PullRequestBody {
    /// `open` or `closed`.
    pub(crate) state: String,
    /// The pull request's current title.
    pub(crate) title: String,
    /// Whether it is a draft.
    #[serde(default)]
    pub(crate) draft: bool,
    /// The target branch and its current commit.
    pub(crate) base: PullRequestSide,
    /// The source branch and its current commit.
    pub(crate) head: PullRequestSide,
}

/// App JWT claims (GitHub: `iat`, `exp` at most ten minutes later, `iss`).
#[derive(serde::Serialize)]
struct AppClaims {
    /// Issued at, backdated a minute for clock drift.
    iat: u64,
    /// Expiry, nine minutes after `iat`.
    exp: u64,
    /// The App id.
    iss: String,
}

/// Why a delivery request to GitHub did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeliveryFailure {
    /// GitHub rate-limited the token; try again after this long.
    Cooldown(Duration),
    /// GitHub could not be reached, failed, or answered unreadably; a
    /// write may still have landed.
    Unavailable,
    /// GitHub refused the request with this client error status; repeating
    /// it cannot succeed.
    Refused(u16),
}

/// A created or updated resource, as far as delivery reads it.
#[derive(Deserialize)]
struct Created {
    /// Its id.
    id: u64,
}

/// One page of `GET .../commits/{sha}/check-runs`.
#[derive(Deserialize)]
struct CheckRunsPage {
    /// The page's Check runs.
    check_runs: Vec<FoundCheckRun>,
}

/// A Check run as delivery looks it up.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct FoundCheckRun {
    /// Its id.
    pub(crate) id: u64,
    /// The execution it reports, when set.
    pub(crate) external_id: Option<String>,
}

/// A pull request review as delivery looks it up.
#[derive(Deserialize)]
struct FoundReview {
    /// Its body; null for a review without one.
    body: Option<String>,
}

/// The path of the GitHub OAuth callback for the tenant whose route key is
/// `route`: its scoped route under the tenant product mount, which both the
/// redirect URI and the binding cookie name.
pub(crate) fn callback_path(route: &TenantSlug) -> String {
    format!("/v1/tenants/{route}/integrations/github/callback")
}

/// The refusal for a GitHub failure Wyrd cannot attribute to the caller.
pub(crate) fn unavailable(operation: &str) -> WyrdError {
    WyrdError::GithubUnavailable {
        message: format!("GitHub did not complete {operation}"),
        details: serde_json::json!({ "operation": operation }),
    }
}

/// A connection refusal naming the failed check.
pub(crate) fn refused(reason: &str, message: &str) -> WyrdError {
    WyrdError::GithubConnectionRefused {
        message: message.to_owned(),
        details: serde_json::json!({ "reason": reason }),
    }
}

/// The deployment's configured GitHub App and its provider protocol.
pub struct GithubApp {
    /// Validated operator configuration, including the App JWT signing key.
    settings: GithubAppSettings,
    /// Screened outbound HTTP for this deployment.
    http: ScreenedHttp,
    /// The code-review pipeline's object cache in Wyrd's object store.
    pub(crate) review_objects: CodeReviewObjects,
    /// The code-review pipeline's metadata cache in Wyrd's PostgreSQL.
    pub(crate) review_metadata: CodeReviewMetadata,
}

/// The code-review pipeline's GitHub transport over the deployment's
/// screened HTTP.
struct ReviewTransport {
    /// Screened outbound HTTP; its clients never follow a redirect.
    http: ScreenedHttp,
    /// The configured API origin without a trailing slash, which takes the
    /// place of GitHub.com's API base in every request URL.
    api_origin: String,
}

impl HttpTransport for ReviewTransport {
    /// Send `request` through a screened client, with its whole-request
    /// timeout; the body streams.
    ///
    /// # Errors
    /// Returns [`TransportError::Failed`] when screening refuses the URL or
    /// the request fails, and [`TransportError::Timeout`] when it times out.
    fn get(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        Box::pin(async move {
            let public = GitHubHost::public();
            let url = match request.url.strip_prefix(public.api_base()) {
                Some(path) => format!("{}{path}", self.api_origin),
                None => request.url,
            };
            let url =
                Url::parse(&url).map_err(|_| TransportError::Failed("invalid URL".to_owned()))?;
            let client = self
                .http
                .client_for(&url)
                .await
                .map_err(|_| TransportError::Failed("screening refused the URL".to_owned()))?;
            let mut builder = client.get(url).timeout(request.timeout);
            for (name, value) in &request.headers {
                builder = builder.header(*name, value);
            }
            let response = builder.send().await.map_err(review_transport_error)?;
            let headers = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_owned(),
                        String::from_utf8_lossy(value.as_bytes()).into_owned(),
                    )
                })
                .collect();
            Ok(HttpResponse {
                status: response.status().as_u16(),
                headers,
                body: Box::new(ReviewBody(response)),
            })
        })
    }
}

/// A streaming response body of [`ReviewTransport`].
struct ReviewBody(reqwest::Response);

impl HttpBody for ReviewBody {
    /// The next chunk of the body, or `None` at its end.
    ///
    /// # Errors
    /// Returns [`TransportError`] when the body stream fails or times out.
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async move {
            self.0
                .chunk()
                .await
                .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
                .map_err(review_transport_error)
        })
    }
}

/// Classify a request failure without its URL, which may carry an archive
/// redirect's signed token.
fn review_transport_error(error: reqwest::Error) -> TransportError {
    if error.is_timeout() {
        TransportError::Timeout
    } else {
        TransportError::Failed(error.without_url().to_string())
    }
}

impl std::fmt::Debug for GithubApp {
    /// Redacting debug: the settings' own redacted form only.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubApp")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl GithubApp {
    /// The App over validated `settings`, reaching GitHub through `http`,
    /// with the code-review pipeline's cache custody.
    ///
    /// Configuration resolution already proved the signing key signs RS256.
    pub const fn new(
        settings: GithubAppSettings,
        http: ScreenedHttp,
        review_objects: CodeReviewObjects,
        review_metadata: CodeReviewMetadata,
    ) -> Self {
        Self {
            settings,
            http,
            review_objects,
            review_metadata,
        }
    }

    /// The code-review pipeline's GitHub client acting with the
    /// repository-scoped installation `token`.
    ///
    /// The pipeline addresses GitHub.com, the only API origin a production
    /// deployment allows; its requests are screened, never follow a
    /// redirect, and reach the configured API origin instead when a
    /// non-production deployment points it elsewhere.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when the token is not a
    /// token GitHub could have issued.
    pub(crate) fn review_client(&self, token: &SecretString) -> Result<GitHubClient, WyrdError> {
        let token = InstallationToken::new(token.expose_secret())
            .map_err(|_| unavailable("the installation token"))?;
        Ok(GitHubClient::with_transport(
            GitHubHost::public(),
            token,
            RequestLimits::default(),
            Box::new(ReviewTransport {
                http: self.http,
                api_origin: self
                    .settings
                    .api_origin
                    .as_str()
                    .trim_end_matches('/')
                    .to_owned(),
            }),
        ))
    }

    /// The validated configuration.
    pub(crate) const fn settings(&self) -> &GithubAppSettings {
        &self.settings
    }

    /// A URL under this deployment's public base.
    pub(crate) fn public(&self, path: &str) -> String {
        format!(
            "{}{path}",
            self.settings.public_url.as_str().trim_end_matches('/')
        )
    }

    /// GitHub's install page for the App, carrying `state`.
    pub(crate) fn install_url(&self, state: &str) -> Url {
        let mut url = self.web(&format!("/apps/{}/installations/new", self.settings.slug));
        url.query_pairs_mut().append_pair("state", state);
        url
    }

    /// GitHub's OAuth authorization page for `state` and the S256
    /// `code_challenge`, returning the user to `redirect_uri`.
    pub(crate) fn authorize_url(
        &self,
        redirect_uri: &str,
        state: &str,
        code_challenge: &str,
    ) -> Url {
        let mut url = self.web("/login/oauth/authorize");
        url.query_pairs_mut()
            .append_pair("client_id", &self.settings.oauth_client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", state)
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256");
        url
    }

    /// Whether `signature` (`X-Hub-Signature-256`) is the webhook secret's
    /// HMAC-SHA256 of `body`, compared in constant time.
    pub(crate) fn verify_webhook(&self, body: &[u8], signature: Option<&str>) -> bool {
        let Some(tag) = signature
            .and_then(|value| value.strip_prefix("sha256="))
            .and_then(|hex_tag| hex::decode(hex_tag).ok())
        else {
            return false;
        };
        wyrd_crypt::verify_hmac_sha256(
            self.settings.webhook_secret.expose_secret().as_bytes(),
            body,
            &tag,
        )
    }

    /// Exchange the user authorization `code` with its PKCE `code_verifier`
    /// for a transient user access token, naming the `redirect_uri` the
    /// authorization was requested with.
    ///
    /// GitHub's web token endpoint answers form-encoded unless asked for
    /// JSON with `Accept: application/json`, which this request sends.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubConnectionRefused`] (`authorization_refused`)
    /// when GitHub refuses the code and [`WyrdError::GithubUnavailable`] when
    /// it cannot be reached or answers unexpectedly.
    pub(crate) async fn exchange_code(
        &self,
        redirect_uri: &str,
        code: &str,
        code_verifier: &SecretString,
    ) -> Result<SecretString, WyrdError> {
        let url = self.web("/login/oauth/access_token");
        let form = [
            ("client_id", self.settings.oauth_client_id.as_str()),
            (
                "client_secret",
                self.settings.oauth_client_secret.expose_secret(),
            ),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier.expose_secret()),
        ];
        let request = self
            .request_accepting(Method::POST, &url, "application/json")
            .await?
            .form(&form);
        let body: TokenBody = self.json(request, "the authorization exchange").await?;
        body.access_token
            .filter(|token| !token.is_empty())
            .map(SecretString::from)
            .ok_or_else(|| {
                refused(
                    "authorization_refused",
                    "GitHub refused the user authorization",
                )
            })
    }

    /// The App's own record of installation `id`; `None` when it is not an
    /// installation of this App.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when GitHub cannot be reached
    /// or answers unexpectedly.
    pub(crate) async fn installation(&self, id: u64) -> Result<Option<AppInstallation>, WyrdError> {
        let url = self.api(&format!("/app/installations/{id}"));
        let request = self
            .request(Method::GET, &url)
            .await?
            .bearer_auth(self.app_jwt()?.expose_secret());
        let response = request
            .send()
            .await
            .map_err(|_| unavailable("the installation read"))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body: InstallationBody = Self::decode(response, "the installation read").await?;
        Ok(
            (body.id == id && body.app_id == self.settings.app_id).then_some(AppInstallation {
                id,
                suspended: body.suspended_at.is_some(),
            }),
        )
    }

    /// Ids of this App's installations the user behind `token` can access.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when GitHub cannot be reached
    /// or answers unexpectedly.
    pub(crate) async fn user_installations(
        &self,
        token: &SecretString,
    ) -> Result<Vec<u64>, WyrdError> {
        let mut ids = Vec::new();
        for page in 1..=MAX_PAGES {
            let url = self.page(&self.api("/user/installations"), page);
            let request = self
                .request(Method::GET, &url)
                .await?
                .bearer_auth(token.expose_secret());
            let body: UserInstallationsPage =
                self.json(request, "the user installation read").await?;
            let last = body.installations.len() < PAGE_SIZE || page * PAGE_SIZE >= body.total_count;
            ids.extend(
                body.installations
                    .into_iter()
                    .filter(|installation| installation.app_id == self.settings.app_id)
                    .map(|installation| installation.id),
            );
            if last {
                break;
            }
        }
        Ok(ids)
    }

    /// Repositories of installation `id` the user behind `token` can access:
    /// the installation's selected repositories, intersected with the user's.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubConnectionRefused`]
    /// (`installation_inaccessible`) when GitHub denies the user the
    /// installation and [`WyrdError::GithubUnavailable`] when it cannot be
    /// reached or answers unexpectedly.
    pub(crate) async fn user_repositories(
        &self,
        token: &SecretString,
        id: u64,
    ) -> Result<Vec<GithubRepositoryAccess>, WyrdError> {
        let mut repositories = Vec::new();
        for page in 1..=MAX_PAGES {
            let url = self.page(
                &self.api(&format!("/user/installations/{id}/repositories")),
                page,
            );
            let response = self
                .request(Method::GET, &url)
                .await?
                .bearer_auth(token.expose_secret())
                .send()
                .await
                .map_err(|_| unavailable("the repository read"))?;
            if matches!(
                response.status(),
                StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
            ) {
                return Err(refused(
                    "installation_inaccessible",
                    "the authorizing GitHub user cannot access this installation",
                ));
            }
            let body: RepositoriesPage = Self::decode(response, "the repository read").await?;
            let last = body.repositories.len() < PAGE_SIZE || page * PAGE_SIZE >= body.total_count;
            repositories.extend(body.repositories.into_iter().map(|repository| {
                GithubRepositoryAccess {
                    repository_id: repository.id.to_string(),
                    full_name: repository.full_name,
                }
            }));
            if last {
                break;
            }
        }
        Ok(repositories)
    }

    /// A short-lived installation access token for installation `id`,
    /// narrowed to `repository_id` and to Contents read, Pull requests write
    /// and Checks write.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubRepositoryInaccessible`] when GitHub
    /// refuses the installation or repository and
    /// [`WyrdError::GithubUnavailable`] when it cannot be reached or answers
    /// unexpectedly.
    pub(crate) async fn installation_token(
        &self,
        id: u64,
        repository_id: u64,
    ) -> Result<SecretString, WyrdError> {
        let url = self.api(&format!("/app/installations/{id}/access_tokens"));
        let response = self
            .request(Method::POST, &url)
            .await?
            .bearer_auth(self.app_jwt()?.expose_secret())
            .json(&serde_json::json!({
                "repository_ids": [repository_id],
                "permissions": {
                    "contents": "read",
                    "pull_requests": "write",
                    "checks": "write",
                },
            }))
            .send()
            .await
            .map_err(|_| unavailable("the installation token request"))?;
        if matches!(
            response.status(),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            return Err(WyrdError::GithubRepositoryInaccessible {
                message: "the installation can no longer reach this repository".to_owned(),
                details: serde_json::json!({ "repository_id": repository_id.to_string() }),
            });
        }
        let body: InstallationTokenBody =
            Self::decode(response, "the installation token request").await?;
        Ok(SecretString::from(body.token))
    }

    /// GitHub's current state of pull request `number` of repository
    /// `repository_id`, read with installation `token`; `None` when GitHub
    /// answers 404 because it no longer shows it to the installation.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when GitHub cannot be reached
    /// or answers anything else unsuccessfully, including the 403 it answers
    /// a rate-limited token, so the delivery stays retryable.
    pub(crate) async fn pull_request(
        &self,
        token: &SecretString,
        repository_id: u64,
        number: u64,
    ) -> Result<Option<PullRequestBody>, WyrdError> {
        let url = self.api(&format!("/repositories/{repository_id}/pulls/{number}"));
        let response = self
            .request(Method::GET, &url)
            .await?
            .bearer_auth(token.expose_secret())
            .send()
            .await
            .map_err(|_| unavailable("the pull request read"))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::decode(response, "the pull request read")
            .await
            .map(Some)
    }

    /// The App's recent webhook delivery log, newest first, read page by
    /// page with GitHub's cursor up to [`MAX_PAGES`] pages.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when GitHub cannot be reached
    /// or answers unexpectedly.
    pub(crate) async fn deliveries<T: DeserializeOwned>(&self) -> Result<Vec<T>, WyrdError> {
        let mut deliveries = Vec::new();
        let mut url = self.api("/app/hook/deliveries");
        url.query_pairs_mut()
            .append_pair("per_page", &PAGE_SIZE.to_string());
        for _ in 0..MAX_PAGES {
            let response = self
                .request(Method::GET, &url)
                .await?
                .bearer_auth(self.app_jwt()?.expose_secret())
                .send()
                .await
                .map_err(|_| unavailable("the delivery log read"))?;
            let next = Self::next_page(response.headers());
            let page: Vec<T> = Self::decode(response, "the delivery log read").await?;
            deliveries.extend(page);
            let Some(next) = next.filter(|next| self.same_api(next)) else {
                break;
            };
            url = next;
        }
        Ok(deliveries)
    }

    /// Ask GitHub to redeliver webhook delivery attempt `id`.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when GitHub cannot be reached
    /// or refuses.
    pub(crate) async fn redeliver(&self, id: u64) -> Result<(), WyrdError> {
        let url = self.api(&format!("/app/hook/deliveries/{id}/attempts"));
        let response = self
            .request(Method::POST, &url)
            .await?
            .bearer_auth(self.app_jwt()?.expose_secret())
            .send()
            .await
            .map_err(|_| unavailable("the redelivery request"))?;
        if !response.status().is_success() {
            tracing::warn!(status = %response.status(), "GitHub refused a redelivery");
            return Err(unavailable("the redelivery request"));
        }
        Ok(())
    }

    /// The Check runs named `name` on commit `head` of repository
    /// `repository_id`, read with installation `token`, every page.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of an unsuccessful read.
    pub(crate) async fn check_runs(
        &self,
        token: &SecretString,
        repository_id: u64,
        head: &str,
        name: &str,
    ) -> Result<Vec<FoundCheckRun>, DeliveryFailure> {
        let mut url = self.api(&format!(
            "/repositories/{repository_id}/commits/{head}/check-runs"
        ));
        url.query_pairs_mut()
            .append_pair("check_name", name)
            .append_pair("filter", "all");
        let pages: Vec<CheckRunsPage> = self.pages(token, url).await?;
        Ok(pages.into_iter().flat_map(|page| page.check_runs).collect())
    }

    /// Create a Check run on repository `repository_id`, answering its id.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of an unsuccessful write; an
    /// [`DeliveryFailure::Unavailable`] write may still have landed, and
    /// dropping the future after it was sent does not undo it.
    pub(crate) async fn create_check_run(
        &self,
        token: &SecretString,
        repository_id: u64,
        body: &impl Serialize,
    ) -> Result<u64, DeliveryFailure> {
        let url = self.api(&format!("/repositories/{repository_id}/check-runs"));
        let created: Created = self.write(token, Method::POST, &url, body).await?;
        Ok(created.id)
    }

    /// Update Check run `id` of repository `repository_id` in place.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of an unsuccessful write; an
    /// [`DeliveryFailure::Unavailable`] write may still have landed, and
    /// dropping the future after it was sent does not undo it.
    pub(crate) async fn update_check_run(
        &self,
        token: &SecretString,
        repository_id: u64,
        id: u64,
        body: &impl Serialize,
    ) -> Result<(), DeliveryFailure> {
        let url = self.api(&format!("/repositories/{repository_id}/check-runs/{id}"));
        let _: Created = self.write(token, Method::PATCH, &url, body).await?;
        Ok(())
    }

    /// The bodies of every review on pull request `number` of repository
    /// `repository_id`, every page.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of an unsuccessful read.
    pub(crate) async fn review_bodies(
        &self,
        token: &SecretString,
        repository_id: u64,
        number: u64,
    ) -> Result<Vec<String>, DeliveryFailure> {
        let url = self.api(&format!(
            "/repositories/{repository_id}/pulls/{number}/reviews"
        ));
        let pages: Vec<Vec<FoundReview>> = self.pages(token, url).await?;
        Ok(pages
            .into_iter()
            .flatten()
            .filter_map(|review| review.body)
            .collect())
    }

    /// Create a review on pull request `number` of repository
    /// `repository_id`.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of an unsuccessful write; an
    /// [`DeliveryFailure::Unavailable`] write may still have landed, and
    /// dropping the future after it was sent does not undo it.
    pub(crate) async fn create_review(
        &self,
        token: &SecretString,
        repository_id: u64,
        number: u64,
        body: &impl Serialize,
    ) -> Result<(), DeliveryFailure> {
        let url = self.api(&format!(
            "/repositories/{repository_id}/pulls/{number}/reviews"
        ));
        let _: Created = self.write(token, Method::POST, &url, body).await?;
        Ok(())
    }

    /// Every page of the installation listing at `url`, up to
    /// [`MAX_PAGES`], following GitHub's `Link` header.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of the first unsuccessful page.
    async fn pages<T: DeserializeOwned>(
        &self,
        token: &SecretString,
        mut url: Url,
    ) -> Result<Vec<T>, DeliveryFailure> {
        url.query_pairs_mut()
            .append_pair("per_page", &PAGE_SIZE.to_string());
        let mut pages = Vec::new();
        for _ in 0..MAX_PAGES {
            let response = self
                .request(Method::GET, &url)
                .await
                .map_err(|_| DeliveryFailure::Unavailable)?
                .bearer_auth(token.expose_secret())
                .send()
                .await
                .map_err(|_| DeliveryFailure::Unavailable)?;
            let next = Self::next_page(response.headers());
            pages.push(Self::answer(response).await?);
            let Some(next) = next.filter(|next| self.same_api(next)) else {
                break;
            };
            url = next;
        }
        Ok(pages)
    }

    /// Send one installation write of `body` to `url`.
    ///
    /// # Errors
    /// Returns the [`DeliveryFailure`] of an unsuccessful write.
    async fn write<T: DeserializeOwned>(
        &self,
        token: &SecretString,
        method: Method,
        url: &Url,
        body: &impl Serialize,
    ) -> Result<T, DeliveryFailure> {
        let response = self
            .request(method, url)
            .await
            .map_err(|_| DeliveryFailure::Unavailable)?
            .bearer_auth(token.expose_secret())
            .json(body)
            .send()
            .await
            .map_err(|_| DeliveryFailure::Unavailable)?;
        Self::answer(response).await
    }

    /// Decode a successful delivery answer or classify its failure: a
    /// rate limit is a cooldown for as long as [`Self::cooldown`] says, a
    /// server error or an undecodable body is unavailable, and any other
    /// client error is a refusal.
    ///
    /// # Errors
    /// Returns the classified [`DeliveryFailure`].
    async fn answer<T: DeserializeOwned>(
        response: reqwest::Response,
    ) -> Result<T, DeliveryFailure> {
        let status = response.status();
        let limited = status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN
                && (response
                    .headers()
                    .contains_key(reqwest::header::RETRY_AFTER)
                    || response
                        .headers()
                        .get("x-ratelimit-remaining")
                        .is_some_and(|remaining| remaining == "0")));
        if limited {
            return Err(DeliveryFailure::Cooldown(Self::cooldown(
                response.headers(),
                chrono::Utc::now().timestamp(),
            )));
        }
        if status.is_server_error() {
            return Err(DeliveryFailure::Unavailable);
        }
        if !status.is_success() {
            return Err(DeliveryFailure::Refused(status.as_u16()));
        }
        let body = read_bounded_body(response)
            .await
            .map_err(|_| DeliveryFailure::Unavailable)?;
        serde_json::from_slice(&body).map_err(|_| DeliveryFailure::Unavailable)
    }

    /// How long a rate-limited answer with `headers`, received at Unix
    /// second `now`, asks delivery to wait: its whole `Retry-After`, else
    /// until its `x-ratelimit-reset` once `x-ratelimit-remaining` is `0`,
    /// else one minute, as GitHub documents.
    fn cooldown(headers: &reqwest::header::HeaderMap, now: i64) -> Duration {
        let number = |name| -> Option<i64> { headers.get(name)?.to_str().ok()?.parse().ok() };
        let seconds = number(reqwest::header::RETRY_AFTER.as_str())
            .or_else(|| {
                (number("x-ratelimit-remaining") == Some(0))
                    .then(|| number("x-ratelimit-reset"))
                    .flatten()
                    .map(|reset| reset.saturating_sub(now).max(1))
            })
            .unwrap_or(60);
        Duration::from_secs(u64::try_from(seconds).unwrap_or(0))
    }

    /// The `rel="next"` target of a response's `Link` header.
    fn next_page(headers: &reqwest::header::HeaderMap) -> Option<Url> {
        let link = headers.get(reqwest::header::LINK)?.to_str().ok()?;
        link.split(',').find_map(|part| {
            let (target, params) = part.split_once(';')?;
            params
                .split(';')
                .any(|param| param.trim() == r#"rel="next""#)
                .then(|| {
                    Url::parse(target.trim().trim_start_matches('<').trim_end_matches('>')).ok()
                })
                .flatten()
        })
    }

    /// Whether `url` is under the configured API origin, so a followed page
    /// link never sends the App JWT elsewhere.
    fn same_api(&self, url: &Url) -> bool {
        Self::under(&self.settings.api_origin, url)
    }

    /// Whether `url` has `base`'s origin and lies under its path.
    fn under(base: &Url, url: &Url) -> bool {
        url.origin() == base.origin() && url.path().starts_with(base.path().trim_end_matches('/'))
    }

    /// `path` under the web origin.
    fn web(&self, path: &str) -> Url {
        Self::join(&self.settings.web_origin, path)
    }

    /// `path` under the API base.
    fn api(&self, path: &str) -> Url {
        Self::join(&self.settings.api_origin, path)
    }

    /// `url` with the listing page parameters.
    fn page(&self, url: &Url, page: usize) -> Url {
        let mut url = url.clone();
        url.query_pairs_mut()
            .append_pair("per_page", &PAGE_SIZE.to_string())
            .append_pair("page", &page.to_string());
        url
    }

    /// `base` with `path` appended.
    ///
    /// # Panics
    /// Never: `base` is a validated http(s) URL and `path` an absolute path
    /// of URL-safe segments.
    fn join(base: &Url, path: &str) -> Url {
        Url::parse(&format!("{}{path}", base.as_str().trim_end_matches('/')))
            .expect("invariant: a configured origin joined with a fixed path is a URL")
    }

    /// A screened request to `url` with the REST API's JSON headers.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when screening refuses the
    /// URL or the client cannot be built.
    async fn request(&self, method: Method, url: &Url) -> Result<RequestBuilder, WyrdError> {
        self.request_accepting(method, url, "application/vnd.github+json")
            .await
    }

    /// A screened request to `url` negotiating `accept`, with GitHub's
    /// user agent and API version headers.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when screening refuses the
    /// URL or the client cannot be built.
    async fn request_accepting(
        &self,
        method: Method,
        url: &Url,
        accept: &'static str,
    ) -> Result<RequestBuilder, WyrdError> {
        let client = self
            .http
            .client_for(url)
            .await
            .map_err(|_| unavailable("a screened request"))?;
        Ok(client
            .request(method, url.clone())
            .header(reqwest::header::ACCEPT, accept)
            .header(reqwest::header::USER_AGENT, "wyrd")
            .header("X-GitHub-Api-Version", API_VERSION))
    }

    /// Send `request` and decode its successful JSON body.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] for a transport failure, a
    /// non-success status, or an undecodable body.
    async fn json<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        operation: &str,
    ) -> Result<T, WyrdError> {
        let response = request.send().await.map_err(|_| unavailable(operation))?;
        Self::decode(response, operation).await
    }

    /// Decode a successful bounded JSON body.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] for a non-success status, an
    /// oversized body, or an undecodable one.
    async fn decode<T: DeserializeOwned>(
        response: reqwest::Response,
        operation: &str,
    ) -> Result<T, WyrdError> {
        if !response.status().is_success() {
            tracing::warn!(status = %response.status(), operation, "GitHub refused a request");
            return Err(unavailable(operation));
        }
        let body = read_bounded_body(response)
            .await
            .map_err(|_| unavailable(operation))?;
        serde_json::from_slice(&body).map_err(|_| unavailable(operation))
    }

    /// A fresh RS256 App JWT.
    ///
    /// # Errors
    /// Returns [`WyrdError::GithubUnavailable`] when the clock is before the
    /// Unix epoch or signing fails.
    fn app_jwt(&self) -> Result<SecretString, WyrdError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| unavailable("App authentication"))?
            .as_secs();
        let claims = AppClaims {
            iat: now.saturating_sub(60),
            exp: now + 540,
            iss: self.settings.app_id.to_string(),
        };
        jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &claims,
            &self.settings.signing_key,
        )
        .map(SecretString::from)
        .map_err(|_| unavailable("App authentication"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The next page is the `rel="next"` target among several links, and a
    /// last page has none.
    ///
    /// # Panics
    /// Panics when a header fails to parse or the next page differs.
    #[test]
    fn next_page_follows_only_the_next_link() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::LINK,
            r#"<https://api.github.com/app/hook/deliveries?cursor=a>; rel="prev", <https://api.github.com/app/hook/deliveries?cursor=b>; rel="next""#
                .parse()
                .expect("header value"),
        );
        assert_eq!(
            GithubApp::next_page(&headers).map(String::from),
            Some("https://api.github.com/app/hook/deliveries?cursor=b".to_owned())
        );
        headers.insert(
            reqwest::header::LINK,
            r#"<https://api.github.com/app/hook/deliveries?cursor=a>; rel="prev""#
                .parse()
                .expect("header value"),
        );
        assert_eq!(GithubApp::next_page(&headers), None);
    }

    /// A page link is followed only under the configured API base, so the
    /// App JWT never reaches another origin or path.
    ///
    /// # Panics
    /// Panics when a URL fails to parse or a link is classified otherwise.
    #[test]
    fn page_links_stay_under_the_api_base() {
        let base = Url::parse("https://ghe.example.com/api/v3/").expect("base");
        let url = |link: &str| Url::parse(link).expect("link");
        assert!(GithubApp::under(
            &base,
            &url("https://ghe.example.com/api/v3/app/hook/deliveries?cursor=b")
        ));
        for foreign in [
            "https://evil.example.com/api/v3/app/hook/deliveries",
            "http://ghe.example.com/api/v3/app/hook/deliveries",
            "https://ghe.example.com/other/app/hook/deliveries",
        ] {
            assert!(!GithubApp::under(&base, &url(foreign)), "{foreign}");
        }
    }

    /// A cooldown lasts the whole `Retry-After`, even past fifteen minutes;
    /// without one, an exhausted primary limit lasts until its reset; with
    /// neither, one minute.
    ///
    /// # Panics
    /// Panics when a header fails to parse or a cooldown differs.
    #[test]
    fn cooldowns_last_as_long_as_github_asks() {
        let headers = |pairs: &[(&'static str, &str)]| {
            let mut headers = reqwest::header::HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(*name, value.parse().expect("header value"));
            }
            headers
        };
        let now = 1_000_000;
        let cases = [
            (headers(&[("retry-after", "1800")]), 1800),
            (
                headers(&[
                    ("x-ratelimit-remaining", "0"),
                    ("x-ratelimit-reset", "1003600"),
                ]),
                3600,
            ),
            (
                headers(&[
                    ("x-ratelimit-remaining", "0"),
                    ("x-ratelimit-reset", "999000"),
                ]),
                1,
            ),
            (headers(&[("x-ratelimit-remaining", "3")]), 60),
            (headers(&[]), 60),
        ];
        for (headers, seconds) in cases {
            assert_eq!(
                GithubApp::cooldown(&headers, now),
                Duration::from_secs(seconds),
                "{headers:?}"
            );
        }
    }
}
