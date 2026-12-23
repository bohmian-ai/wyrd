//! Thin napi projection of the shared [`wyrd_client::WyrdClient`].
//!
//! Construction resolves exactly as the Rust client does, and
//! [`NativeWyrdClient::on_behalf_of`] calls the Rust RFC 8693 exchange. Token
//! exchange, caching, renewal, and errors stay in the Rust owner.

use napi::Env;
use napi::bindgen_prelude::PromiseRaw;
use napi_derive::napi;
use secrecy::SecretString;
use wyrd_client::WyrdClient;
use wyrd_client::bifrost::BifrostOptions;
use wyrd_client::bifrost::{Bifrost, TableConfig};
use wyrd_client::transport::BrowserSession;
use wyrd_spec::auth::TokenAudience;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;

use crate::{NativeBifrostConnection, NativeTableConfig, NativeTableConfigResult, NativeWyrdError};

/// Node-facing handle to one authenticated [`WyrdClient`].
#[napi]
pub struct NativeWyrdClient {
    /// Shared transport plus authentication state.
    pub(crate) client: WyrdClient,
}

/// Closed result of building or delegating one client: a handle or a catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeWyrdClientResult {
    /// Client when construction or the exchange succeeded.
    pub client: Option<NativeWyrdClient>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

impl NativeWyrdClientResult {
    /// Project one client outcome onto the closed result.
    pub(crate) fn from_outcome(outcome: Result<WyrdClient, WyrdError>) -> Self {
        match outcome {
            Ok(client) => Self {
                client: Some(NativeWyrdClient { client }),
                error: None,
            },
            Err(error) => Self {
                client: None,
                error: Some(NativeWyrdError::from_wyrd(&error)),
            },
        }
    }
}

/// Closed result of reading one client's current bearer: a token or a catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeAccessTokenResult {
    /// Current bearer when the auth path produced one.
    pub token: Option<String>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

/// Builds one client without performing IO.
///
/// Omitted arguments resolve through `client_from_options`: the environment,
/// then the saved `wyrd auth login` for this server (the one for
/// `WYRD_TENANT` when set, otherwise the newest), then
/// `~/.config/wyrd/credentials.toml`. A `workload_uid` runs the client as
/// that exact root, as [`NativeWyrdClient::for_workload`] does; omitted,
/// `WYRD_WORKLOAD_UID` is read. Failures are returned as catalog metadata,
/// including `WYRD_CLIENT_401_SAVED_LOGIN_UNUSABLE` when this server has saved
/// logins but none for `WYRD_TENANT` and `WYRD_SPEC_400_VALIDATION` for a
/// `workload_uid` that is not a UUIDv7.
#[napi]
pub fn connect_wyrd_client(
    server_url: Option<String>,
    credential: Option<String>,
    grpc_url: Option<String>,
    workload_uid: Option<String>,
) -> NativeWyrdClientResult {
    let client = workload_uid
        .as_deref()
        .map(parse_workload_uid)
        .transpose()
        .and_then(|workload_uid| {
            let client = wyrd_client::bifrost::client_from_options(
                server_url.as_deref(),
                credential.as_deref(),
                grpc_url.as_deref(),
            )
            .map_err(|error| WyrdError::from(&error))?;
            Ok(match workload_uid {
                Some(uid) => client.for_workload(uid),
                None => client,
            })
        });
    drop(server_url);
    drop(credential);
    drop(grpc_url);
    NativeWyrdClientResult::from_outcome(client)
}

/// Parse a caller's workload root.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming `workload_uid` when `uid` is not a
/// UUIDv7.
fn parse_workload_uid(uid: &str) -> Result<CardUid, WyrdError> {
    CardUid::new(uid).map_err(|error| WyrdError::Validation {
        message: format!("workload_uid is invalid: {error}"),
        details: serde_json::json!({ "field": "workload_uid" }),
    })
}

/// Builds one client that acts as a forwarded Rust-owned browser session.
///
/// For a server-side web host only: `cookie` is the browser's single
/// `wyrd_session_<tenant>=<value>` cookie pair and `origin` the public origin
/// it was issued at. Construction performs no IO and consults no ambient
/// credential; a malformed session or server URL is returned as catalog
/// metadata.
#[napi]
pub fn connect_browser_session_client(
    server_url: String,
    cookie: String,
    origin: String,
) -> NativeWyrdClientResult {
    let client = BrowserSession::new(SecretString::from(cookie), &origin)
        .and_then(|session| WyrdClient::for_browser_session(&server_url, session));
    NativeWyrdClientResult::from_outcome(client.map_err(|error| WyrdError::from(&error)))
}

#[napi]
impl NativeWyrdClient {
    /// Returns the effective HTTP server URL this client sends requests to.
    #[napi(getter)]
    pub fn server_url(&self) -> String {
        self.client.server_url().to_owned()
    }

    /// Returns the effective gRPC endpoint: the explicit `grpc_url` when one
    /// was given, then the saved `[client].grpc_url`, then `WYRD_GRPC_URL`;
    /// else an `https` server URL's own origin (443 unless it names a port)
    /// or an `http` server URL's host on port `50051`.
    #[napi(getter)]
    pub fn grpc_url(&self) -> String {
        self.client.grpc_url().to_owned()
    }

    /// Returns a current bearer for this client's credential.
    ///
    /// Reads through the Rust client's shared auth middleware, so an expired
    /// token is renewed there; nothing is cached in Node. A refusal or
    /// transport failure is returned as catalog metadata.
    #[napi]
    pub fn access_token<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeAccessTokenResult>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            Ok({
                match client.access_token().await {
                    Ok(bearer) => NativeAccessTokenResult {
                        token: Some(bearer.expose().to_owned()),
                        error: None,
                    },
                    Err(error) => NativeAccessTokenResult {
                        token: None,
                        error: Some(NativeWyrdError::from_wyrd(&error)),
                    },
                }
            })
        })
    }

    /// Returns a client that acts for the holder of `subject_token`.
    ///
    /// This client's credential is the actor. The first exchange runs here so a
    /// refusal is returned at the call site; the returned client re-exchanges
    /// in Rust before expiry. An `audience` other than `wyrd` or `bifrost` is a
    /// `WYRD_SPEC_400_VALIDATION` result.
    #[napi]
    pub fn on_behalf_of<'env>(
        &self,
        env: &'env Env,
        subject_token: String,
        audience: String,
    ) -> napi::Result<PromiseRaw<'env, NativeWyrdClientResult>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            let audience: TokenAudience =
                match serde_json::from_value(serde_json::Value::String(audience)) {
                    Ok(audience) => audience,
                    Err(error) => {
                        return Ok(NativeWyrdClientResult::from_outcome(Err(
                            WyrdError::Validation {
                                message: format!("audience is invalid: {error}"),
                                details: serde_json::json!({ "field": "audience" }),
                            },
                        )));
                    }
                };
            Ok(NativeWyrdClientResult::from_outcome(
                client
                    .on_behalf_of(SecretString::from(subject_token), audience)
                    .await,
            ))
        })
    }

    /// Returns the exact Service Card UID this client runs as, or
    /// `null` for rootless work.
    #[napi(getter)]
    pub fn workload_uid(&self) -> Option<String> {
        self.client
            .workload_uid()
            .map(|uid| uid.as_str().to_owned())
    }

    /// Returns the deployment environment correlation tag this client's
    /// requests carry, or `null` when none is configured.
    #[napi(getter)]
    pub fn deployment_environment(&self) -> Option<String> {
        self.client
            .auth()
            .deployment_environment()
            .map(str::to_owned)
    }

    /// Returns a client that runs as the exact Service root
    /// `workload_uid`, sharing this client's credential and connection pools
    /// but not its token cache. Performs no IO; a `workload_uid` that is not a
    /// UUIDv7 is a `WYRD_SPEC_400_VALIDATION` result.
    #[napi]
    pub fn for_workload(&self, workload_uid: String) -> NativeWyrdClientResult {
        NativeWyrdClientResult::from_outcome(
            parse_workload_uid(&workload_uid).map(|uid| self.client.for_workload(uid)),
        )
    }

    /// Connects one Bifrost client over this client's authentication and
    /// transport, optionally already bound to a write target.
    ///
    /// Every public Bifrost surface connects through here, so a delegated
    /// client reads and writes as its subject with its actor attributed, and
    /// an omitted TypeScript client is the ambient [`connect_wyrd_client`].
    ///
    /// # Arguments
    ///
    /// * `table` - The serialized write target to bind, or `None` for none.
    /// * `client_byte_limit_bytes` - The handle-wide ingestion byte budget, or
    ///   `None` for the 256 MiB default.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the supplied table config is not one
    /// serialized `TableConfig`; the byte-budget and ingest-dial failures are
    /// returned as catalog metadata.
    #[napi]
    pub fn connect_bifrost<'env>(
        &self,
        env: &'env Env,
        table: Option<NativeTableConfig>,
        client_byte_limit_bytes: Option<i64>,
    ) -> napi::Result<PromiseRaw<'env, NativeBifrostConnection>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            let table = table.map(|table| table.parse()).transpose()?;
            Ok(NativeBifrostConnection::from_outcome(
                Bifrost::connect_with(
                    &client,
                    BifrostOptions {
                        table,
                        queue: crate::queue_config(client_byte_limit_bytes),
                    },
                )
                .await,
            ))
        })
    }

    /// Fetches an already-registered table's config by name as this client.
    ///
    /// # Arguments
    ///
    /// * `table` - The table's `namespace.name`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the described config cannot be encoded;
    /// transport and server refusals are returned as catalog metadata.
    #[napi]
    pub fn describe_table_config<'env>(
        &self,
        env: &'env Env,
        table: String,
    ) -> napi::Result<PromiseRaw<'env, NativeTableConfigResult>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            match TableConfig::describe_with(&client, &table).await {
                Ok(config) => Ok(NativeTableConfigResult {
                    config: Some(NativeTableConfig::project(&config)?),
                    error: None,
                }),
                Err(error) => Ok(NativeTableConfigResult {
                    config: None,
                    error: Some(NativeWyrdError::from_wyrd(&WyrdError::from(&error))),
                }),
            }
        })
    }
}
