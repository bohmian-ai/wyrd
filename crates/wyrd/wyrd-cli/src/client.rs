//! The CLI's one construction of the shared Wyrd client.
//!
//! Every command that calls a Wyrd route reaches the server through
//! [`wyrd_client`]: the CLI owns no transport, assembles no authentication
//! header, and maps no status code of its own. A command that needs something
//! the shared client cannot express is evidence the client is missing a
//! capability, not licence for the command to hand-roll one.
//!
//! Commands take only `--server`: the credential comes from the ambient chain
//! [`ClientConfig::resolve_credential`] reads — `WYRD_ACCESS_TOKEN`, workload
//! identity, `WYRD_API_KEY`, or `credentials.toml` — via [`from_global`], so a
//! secret never enters argv, shell history, or the derived `Debug` of parsed
//! arguments. The client classifies what it finds — an API key is exchanged,
//! an access token is presented verbatim — so an operator never has to say
//! which kind they hold.

use std::sync::Arc;

use wyrd_client::auth::AuthMiddleware;
use wyrd_client::config::ClientConfig;
use wyrd_client::error::WyrdClientError;
use wyrd_client::transport::HttpTransport;
use wyrd_client::{
    Analytics, Evidence, Experiments, GithubConnection, GlobalConfig, OperatorConnections,
    Principals, Rum,
    WyrdClient,
};

use crate::error::WyrdCliError;

/// Build a client from the ambient configuration, optionally re-pointed.
///
/// This is the default for a command that administers the deployment the user
/// is already configured against — `wyrd declare`, `wyrd get` — where the
/// credential comes from the same chain the SDKs read. `server` overrides only
/// the endpoint, so `--server` can aim an otherwise ambient invocation
/// elsewhere.
///
/// # Errors
/// Returns [`WyrdCliError::NoCredentials`] when the chain yields nothing,
/// [`WyrdCliError::ClientConfig`] for a rejected endpoint, and
/// [`WyrdCliError::ClientTransport`] when the HTTP stack cannot be assembled.
pub fn from_global(server: Option<&str>) -> Result<WyrdClient, WyrdCliError> {
    let global = GlobalConfig::load().map_err(map_client_error)?;
    assemble(ClientConfig::from_global_with_overrides(
        &global, server, None,
    ))
}

/// Use the caller's client, or build one from the ambient configuration.
///
/// The in-process command functions take an optional [`WyrdClient`] so a
/// program acting for a principal other than the deployment default passes
/// that principal's client instead of changing the process environment.
/// Omitted, the command resolves exactly as the executable does without
/// `--server`.
///
/// # Errors
/// Returns the construction errors of [`from_global`] when `client` is `None`.
pub fn explicit_or_ambient(client: Option<WyrdClient>) -> Result<WyrdClient, WyrdCliError> {
    client.map_or_else(|| from_global(None), Ok)
}

/// Validate one configuration and stack the client layers over it.
///
/// The single place the CLI walks the shared client's assembly ladder:
/// validate the endpoint, resolve the credential, wrap it in the token
/// middleware, and give the transport that middleware to authenticate with.
///
/// # Errors
/// Returns [`WyrdCliError::NoCredentials`], [`WyrdCliError::ClientConfig`], or
/// [`WyrdCliError::ClientTransport`] as the failing rung dictates.
fn assemble(config: ClientConfig) -> Result<WyrdClient, WyrdCliError> {
    config.http.validate().map_err(map_client_error)?;
    let credential = config.resolve_credential().map_err(map_client_error)?;
    let auth = AuthMiddleware::new(&config, credential).map_err(map_client_error)?;
    let http = HttpTransport::new(&config.http, Arc::clone(&auth)).map_err(map_client_error)?;
    Ok(WyrdClient::from_parts(auth, http, config.grpc))
}

/// Build the tenant principal-administration handle for one deployment.
///
/// The credential comes from the ambient chain rather than an argument, so an
/// administrative secret never enters argv; `server` re-points only the
/// endpoint.
///
/// # Errors
/// Returns the same construction errors as [`from_global`], or the stable error of a refused required credential exchange.
pub async fn principals(server: &str) -> Result<Principals, WyrdCliError> {
    Ok(Principals::connect_with(&from_global(Some(server))?).await?)
}

/// Build the tenant Operator connection handle for one deployment.
///
/// The administrator's credential comes from the ambient chain; `server`
/// re-points only the endpoint.
///
/// # Errors
/// Returns the same construction errors as [`from_global`], or the stable error of a refused required credential exchange.
pub async fn operator_connections(server: &str) -> Result<OperatorConnections, WyrdCliError> {
    Ok(OperatorConnections::connect_with(&from_global(Some(server))?).await?)
}

/// Build the saved analytics handle for one deployment.
///
/// The caller's credential comes from the ambient chain; `server` re-points
/// only the endpoint.
///
/// # Errors
/// Returns the same construction errors as [`from_global`], or the stable error of a refused required credential exchange.
pub async fn analytics(server: &str) -> Result<Analytics, WyrdCliError> {
    Ok(Analytics::connect_with(&from_global(Some(server))?).await?)
}

/// Build the tenant GitHub connection handle for one deployment.
///
/// The caller's credential comes from the ambient chain; `server` re-points
/// only the endpoint.
///
/// # Errors
/// Returns the same construction errors as [`from_global`], or the stable error of a refused required credential exchange.
pub async fn github(server: &str) -> Result<GithubConnection, WyrdCliError> {
    Ok(GithubConnection::connect_with(&from_global(Some(server))?).await?)
}

/// Build the browser RUM handle for one deployment.
///
/// The caller's credential comes from the ambient chain; `server` re-points
/// only the endpoint.
///
/// # Errors
/// Returns the same construction errors as [`from_global`], or the stable error of a refused required credential exchange.
pub async fn rum(server: &str) -> Result<Rum, WyrdCliError> {
    Ok(Rum::connect_with(&from_global(Some(server))?).await?)
}

/// Build the deferred evidence publisher for one deployment.
///
/// The caller's credential comes from the ambient chain; `server` re-points
/// only the endpoint.
///
/// # Errors
/// Returns the same construction errors as [`from_global`], or the stable error of a refused required credential exchange.
pub async fn evidence(server: &str) -> Result<Evidence, WyrdCliError> {
    Ok(Evidence::connect_with(&from_global(Some(server))?).await?)
}

/// Build the Experiment tracking handle for one deployment.
///
/// The caller's credential comes from the ambient chain; `server` re-points
/// only the endpoint.
///
/// # Errors
/// Returns the same construction errors as [`from_global`], or the stable error of a refused required credential exchange.
pub async fn experiments(server: &str) -> Result<Experiments, WyrdCliError> {
    Ok(Experiments::connect_with(&from_global(Some(server))?).await?)
}

/// Project a client-assembly failure onto the CLI's local error catalog.
///
/// Only construction reaches here. A failure of the request itself is already a
/// stable [`wyrd_spec::error::WyrdError`] from the shared client and is reported
/// as one, never re-mapped from a status code.
pub fn map_client_error(error: WyrdClientError) -> WyrdCliError {
    match error {
        WyrdClientError::NoCredentials => WyrdCliError::NoCredentials,
        WyrdClientError::Config { field, reason } => WyrdCliError::ClientConfig {
            detail: format!("{field}: {reason}"),
        },
        WyrdClientError::TransportDown { transport, message } => WyrdCliError::ClientTransport {
            detail: format!("{transport}: {message}"),
        },
        saved @ WyrdClientError::SavedLogin { .. } => WyrdCliError::Server {
            source: saved.into(),
        },
    }
}
