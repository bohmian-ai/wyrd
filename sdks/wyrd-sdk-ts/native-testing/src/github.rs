//! Test-tier napi projection of the loopback GitHub App and the signed-in
//! browser that completes a connection, for TypeScript journeys only.

use napi::Result;
use napi_derive::napi;
use serde_json::Value;
use wyrd_testing::github::{
    BrowserAnswer, DeliveryFault, GithubAppMock, GithubBrowser, HeldAnswer, PullRequest,
};

use crate::reason;

/// The loopback GitHub App a test server was started with.
#[napi]
pub struct NativeGithubAppMock {
    /// The shared mock the server is configured against.
    pub(crate) mock: GithubAppMock,
}

/// One repository an installation selects.
#[napi(object)]
pub struct NativeGithubRepository {
    /// Provider repository id.
    pub id: u32,
    /// `owner/name`.
    pub full_name: String,
}

#[napi]
impl NativeGithubAppMock {
    /// The host Wyrd reports in its connection view.
    #[napi(getter)]
    #[must_use]
    pub fn host(&self) -> String {
        self.mock.host()
    }

    /// Install the App as `id` with `repositories` selected.
    #[napi]
    pub fn add_installation(&self, id: u32, repositories: Vec<NativeGithubRepository>) {
        let repositories: Vec<(u64, &str)> = repositories
            .iter()
            .map(|repository| (u64::from(repository.id), repository.full_name.as_str()))
            .collect();
        self.mock.add_installation(u64::from(id), &repositories);
    }

    /// Create GitHub user `login` with access to `installations`.
    #[napi]
    pub fn add_user(&self, login: String, installations: Vec<u32>) {
        let installations: Vec<u64> = installations.into_iter().map(u64::from).collect();
        self.mock.add_user(&login, &installations);
    }

    /// Deny user `login` repository `repository_id`.
    #[napi]
    pub fn hide_repository(&self, login: String, repository_id: u32) {
        self.mock.hide_repository(&login, u64::from(repository_id));
    }

    /// Sign the browser in to GitHub as `login`.
    #[napi]
    pub fn sign_in(&self, login: String) {
        self.mock.sign_in(&login);
    }

    /// Make the install page select installation `id`.
    #[napi]
    pub fn install_target(&self, id: u32) {
        self.mock.install_target(u64::from(id));
    }

    /// Serve retained PR source from an installation repository's exact
    /// `GET` path, including its query, with a successful response.
    ///
    /// This projects the shared GitHub fixture's existing source reader;
    /// the bytes may contain JSON, a raw blob, or a repository archive.
    ///
    /// # Panics
    /// Panics only if the invariant HTTP success status cannot be represented.
    #[napi]
    pub fn serve_repository(
        &self,
        repository: u32,
        path: String,
        body: napi::bindgen_prelude::Buffer,
    ) {
        self.mock.serve_repository(
            u64::from(repository),
            &path,
            200_u16
                .try_into()
                .expect("200 is a valid HTTP success status"),
            body.to_vec(),
        );
    }

    /// Make pull request `number` of `repository` open on `main` at
    /// `base_sha` with head `head_sha` from the same repository, or a draft
    /// or closed one, replacing any earlier state.
    #[napi]
    pub fn set_pull_request(
        &self,
        repository: u32,
        number: u32,
        base_sha: String,
        head_sha: String,
        draft: Option<bool>,
        open: Option<bool>,
    ) {
        let repository = u64::from(repository);
        let mut pull_request = PullRequest::open(repository, &base_sha, &head_sha);
        pull_request.draft = draft.unwrap_or(false);
        pull_request.open = open.unwrap_or(true);
        self.mock
            .set_pull_request(repository, u64::from(number), pull_request);
    }

    /// Deliver GitHub's signed `pull_request` webhook for `action` on pull
    /// request `number` of `repository` under `installation`, from its
    /// current state, to `server_base`; returns the HTTP status.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the request cannot be sent.
    ///
    /// # Panics
    ///
    /// Panics when the mock holds no such pull request.
    #[napi]
    pub fn deliver_pull_request(
        &self,
        server_base: String,
        installation: u32,
        repository: u32,
        number: u32,
        action: String,
    ) -> Result<u32> {
        let payload = self.mock.pull_request_event(
            u64::from(installation),
            u64::from(repository),
            u64::from(number),
            &action,
        );
        wyrd_runtime::runtime()
            .block_on(self.mock.deliver(&server_base, "pull_request", &payload))
            .map(|status| u32::from(status.as_u16()))
            .map_err(reason)
    }

    /// Answer the next Check run or review request whose method and path
    /// start with `request`, such as `POST /check-runs`, with `fault`:
    /// `refuse` answers `422` and applies nothing; `lose_answer` applies the
    /// write, then answers `504`, as when GitHub's answer never reaches Wyrd.
    ///
    /// # Errors
    ///
    /// Returns a napi error for any other `fault`.
    #[napi]
    pub fn fail_next_delivery_request(&self, request: String, fault: String) -> Result<()> {
        let fault = match fault.as_str() {
            "refuse" => DeliveryFault::Refuse,
            "lose_answer" => DeliveryFault::LoseAnswer,
            other => return Err(reason(format!("unknown delivery fault `{other}`"))),
        };
        self.mock.fail_next_delivery_request(&request, fault);
        Ok(())
    }

    /// Hold the next Check run or review request starting with `request`
    /// until released, then answer it `502 Bad Gateway`.
    #[napi]
    #[must_use]
    pub fn stall_next_delivery_request(&self, request: String) -> NativeHeldAnswer {
        NativeHeldAnswer {
            hold: self.mock.stall_next_delivery_request(&request),
        }
    }

    /// Every Check run and review request GitHub received, as its method and
    /// path, in arrival order.
    #[napi]
    #[must_use]
    pub fn delivery_requests(&self) -> Vec<String> {
        self.mock
            .delivery_requests()
            .into_iter()
            .map(|(_, request)| request)
            .collect()
    }

    /// Every code, token and secret the mock issued, for leak assertions.
    #[napi]
    #[must_use]
    pub fn secrets(&self) -> Vec<String> {
        self.mock.secrets()
    }
}

/// One GitHub answer the mock holds until the journey releases it.
#[napi]
pub struct NativeHeldAnswer {
    /// The shared hold the mock's route waits on.
    hold: HeldAnswer,
}

#[napi]
impl NativeHeldAnswer {
    /// Resolve once the held request has arrived and its answer is fixed.
    #[napi]
    pub async fn arrived(&self) {
        self.hold.arrived().await;
    }

    /// Let the held answer go.
    #[napi]
    pub fn release(&self) {
        self.hold.release();
    }
}

/// The final answer of one browser navigation.
#[napi(object)]
pub struct NativeBrowserAnswer {
    /// Final HTTP status.
    pub status: u32,
    /// Final body, parsed as JSON when it is JSON.
    pub body: Value,
    /// The last Wyrd callback URL visited, for replay.
    pub callback_url: Option<String>,
}

impl From<BrowserAnswer> for NativeBrowserAnswer {
    /// Project the harness answer, keeping only what a journey asserts on.
    fn from(answer: BrowserAnswer) -> Self {
        Self {
            status: u32::from(answer.status),
            callback_url: answer.callback_url().map(ToString::to_string),
            body: answer.body,
        }
    }
}

/// A browser signed in to one Wyrd tenant that follows redirects across
/// Wyrd and the GitHub mock.
#[napi]
pub struct NativeGithubBrowser {
    /// The harness browser holding Wyrd's cookies.
    browser: GithubBrowser,
}

#[napi]
impl NativeGithubBrowser {
    /// Navigate to `url` and follow redirects until a final answer.
    ///
    /// # Errors
    ///
    /// Returns a napi error when a hop cannot be sent or the redirect chain
    /// is too long.
    #[napi]
    pub fn open(&mut self, url: String) -> Result<NativeBrowserAnswer> {
        wyrd_runtime::runtime()
            .block_on(self.browser.open(&url))
            .map(NativeBrowserAnswer::from)
            .map_err(reason)
    }
}

/// Sign a browser in to tenant `tenant` at `server_base` as a local human
/// password User through `POST /auth/browser/password/login`.
///
/// # Errors
///
/// Returns a napi error when sign-in refuses, sets no session cookie, or
/// cannot be sent.
#[napi]
pub fn sign_in_github_browser(
    server_base: String,
    tenant: String,
    username: String,
    password: String,
) -> Result<NativeGithubBrowser> {
    wyrd_runtime::runtime()
        .block_on(GithubBrowser::sign_in_password(
            &server_base,
            &tenant,
            &username,
            &password,
        ))
        .map(|browser| NativeGithubBrowser { browser })
        .map_err(reason)
}
