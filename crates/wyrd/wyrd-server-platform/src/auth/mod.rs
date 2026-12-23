//! Browser login, OAuth/OIDC, social login, CLI login, JWT-bearer exchange,
//! token revocation, metadata, and auth HTTP routes.

pub mod browser;
pub mod callback;
pub mod cli_login;
pub mod jwt_bearer;
pub mod metadata;
pub mod oauth;
pub mod revoke;
pub mod routes;
pub mod social;
