//! `wyrd principal user create|invite|password-reset`: an administrator adds a
//! local password User directly, issues a one-time signup invitation, or
//! issues a one-time password reset code. Each verb is one call through
//! `wyrd_client::Principals`.

use std::io;
use std::process::ExitCode;

use clap::{Args, Subcommand};
use wyrd_spec::auth::{CreateUserInvitationRequest, CreateUserRequest, SecretBearer};

use crate::error::WyrdCliError;
use crate::principal::credential::{TenantEndpoint, principal_id};

/// Local User verbs; all need User management and tenant administration.
#[derive(Debug, Subcommand)]
pub enum UserCommand {
    /// Create a local User; the password is read from standard input.
    Create(CreateUserArgs),
    /// Issue a one-time signup invitation and print its code, once.
    Invite(InviteArgs),
    /// Issue a one-time password reset code for a local User, once.
    PasswordReset(PasswordResetArgs),
}

/// The User to create.
#[derive(Debug, Args)]
pub struct CreateUserArgs {
    /// Username the User signs in with.
    #[arg(long, value_name = "NAME")]
    pub username: String,
    /// `ROLE:SCOPE` to bind, such as `admin:all`; repeat for several.
    #[arg(long = "grant", value_name = "ROLE:SCOPE", required = true, value_parser = crate::principal::access::parse_assignment)]
    pub grants: Vec<wyrd_spec::auth::ScopedRoleAssignment>,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// The invitations to issue.
#[derive(Debug, Args)]
pub struct InviteArgs {
    /// Email address to invite; repeat for several. Each gets its own link.
    #[arg(long = "recipient", value_name = "EMAIL", required = true)]
    pub recipients: Vec<String>,
    /// `ROLE:SCOPE` the enrolled User receives, such as
    /// `viewer:Repository/payments`; repeat for several.
    #[arg(long = "grant", value_name = "ROLE:SCOPE", required = true, value_parser = crate::principal::access::parse_assignment)]
    pub grants: Vec<wyrd_spec::auth::ScopedRoleAssignment>,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// The local User whose password is being reset.
#[derive(Debug, Args)]
pub struct PasswordResetArgs {
    /// Local password User id to issue a one-time reset code for.
    #[arg(value_name = "PRINCIPAL_ID")]
    pub principal_id: String,
    /// Deployment; the credential comes from the ambient chain.
    #[command(flatten)]
    pub endpoint: TenantEndpoint,
}

/// Dispatch one local User verb.
///
/// # Errors
/// Returns [`WyrdCliError::Io`] when standard input cannot be read,
/// [`WyrdCliError::InvalidArgument`] when a principal id is not a UUID, and
/// the server's stable Wyrd error when the caller is unauthorized, the
/// username or password is outside policy or taken, the User is missing, or a
/// Role does not exist.
pub async fn dispatch(command: UserCommand) -> Result<ExitCode, WyrdCliError> {
    match command {
        UserCommand::Create(args) => create(args).await,
        UserCommand::Invite(args) => invite(args).await,
        UserCommand::PasswordReset(args) => password_reset(args).await,
    }
}

/// Create the User with the password on standard input, minus one trailing
/// line ending, so it never enters argv or shell history.
///
/// # Errors
/// Returns the errors documented on [`dispatch`].
async fn create(args: CreateUserArgs) -> Result<ExitCode, WyrdCliError> {
    let mut input = String::new();
    io::Read::read_to_string(&mut io::stdin().lock(), &mut input)
        .map_err(|source| WyrdCliError::Io { source })?;
    let password = input.strip_suffix('\n').map_or(input.as_str(), |line| {
        line.strip_suffix('\r').unwrap_or(line)
    });
    let created = crate::client::principals(args.endpoint.server.as_str())
        .await?
        .create_user(&CreateUserRequest {
            username: args.username,
            password: SecretBearer::new(password.to_owned()),
            assignments: args.grants,
        })
        .await
        .map_err(|source| WyrdCliError::Server { source })?;
    println!("principal_id: {}", created.principal_id);
    println!("username: {}", created.username);
    Ok(ExitCode::SUCCESS)
}

/// Issue one invitation per recipient and print each link, which is shown
/// only once.
///
/// # Errors
/// Returns the errors documented on [`dispatch`].
async fn invite(args: InviteArgs) -> Result<ExitCode, WyrdCliError> {
    let issued = crate::client::principals(args.endpoint.server.as_str())
        .await?
        .invite_user(&CreateUserInvitationRequest {
            recipients: args.recipients,
            assignments: args.grants,
        })
        .await
        .map_err(|source| WyrdCliError::Server { source })?;
    for issued in &issued.invitations {
        println!("recipient: {}", issued.invitation.recipient);
        println!("invitation_id: {}", issued.invitation.id);
        println!("invitation_link: {}", issued.invitation_link.expose());
        println!("delivery: {}", issued.invitation.delivery.as_str());
        println!("expires_at: {}", issued.invitation.expires_at.to_rfc3339());
    }
    println!("This is the only time these links are shown. Anyone holding one can enroll once.");
    Ok(ExitCode::SUCCESS)
}

/// Issue a one-time password reset code for a local User and print the code
/// once, separately from the safe reset URL.
///
/// # Errors
/// Returns [`WyrdCliError::InvalidArgument`] when the principal id is not a
/// UUID, and the server's stable Wyrd error when the caller is unauthorized or
/// the id names no local password User.
async fn password_reset(args: PasswordResetArgs) -> Result<ExitCode, WyrdCliError> {
    let principal_id = principal_id(&args.principal_id)?;
    let issued = crate::client::principals(args.endpoint.server.as_str())
        .await?
        .password_reset(&principal_id)
        .await
        .map_err(|source| WyrdCliError::Server { source })?;
    println!("principal_id: {}", issued.reset.principal_id);
    println!("reset_id: {}", issued.reset.id);
    println!("reset_url: {}", issued.reset_url);
    println!("reset_code: {}", issued.reset_code.expose());
    println!("expires_at: {}", issued.reset.expires_at.to_rfc3339());
    println!(
        "This is the only time this reset code is shown. Enter it manually on the reset page."
    );
    Ok(ExitCode::SUCCESS)
}
