//! Thin napi projection of the Rust-owned tenant usage handle.
//!
//! Every read delegates to `wyrd_client::usage::Usage`; this module only
//! decodes the query and projects the report through
//! [`NativeLifecycleResult`].

use napi::Env;
use napi::bindgen_prelude::PromiseRaw;
use napi_derive::napi;
use wyrd_client::usage::{Usage, UsageQuery};

use crate::client::NativeWyrdClient;
use crate::gateway::decode;
use crate::{NativeLifecycleResult, NativeWyrdError};

/// Tenant-scoped usage handle over the shared `wyrd_client` handle.
#[napi]
pub struct NativeUsage {
    /// Shared handle owning transport and authentication.
    usage: Usage,
}

/// Closed result of connecting one usage handle: the handle or a catalog
/// error.
#[napi(object, object_from_js = false)]
pub struct NativeUsageConnection {
    /// Connected handle when the connection succeeded.
    pub handle: Option<NativeUsage>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

#[napi]
impl NativeWyrdClient {
    /// Connects one usage handle that calls the server as this client.
    ///
    /// Completes any credential exchange this client requires before
    /// resolving, as `Usage::connect_with` does. A refused or unreachable
    /// exchange is returned as catalog metadata.
    ///
    /// # Errors
    ///
    /// Never returns a napi error; failures are carried in the result.
    #[napi]
    pub fn usage<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeUsageConnection>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            Ok(match Usage::connect_with(&client).await {
                Ok(usage) => NativeUsageConnection {
                    handle: Some(NativeUsage { usage }),
                    error: None,
                },
                Err(error) => NativeUsageConnection {
                    handle: None,
                    error: Some(NativeWyrdError::from_wyrd(&error)),
                },
            })
        })
    }
}

#[napi]
impl NativeUsage {
    /// Reads the caller tenant's usage for one JSON-encoded `UsageQuery`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the report cannot be serialized; a
    /// malformed query or a server refusal is returned in the result.
    #[napi]
    pub fn read<'env>(
        &self,
        env: &'env Env,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let usage = self.usage.clone();
        crate::trace::spawn(env, async move {
            let query = match decode::<UsageQuery>(&query_json, "query") {
                Ok(query) => query,
                Err(error) => return NativeLifecycleResult::outcome::<()>(Err(error)),
            };
            NativeLifecycleResult::outcome(usage.read(&query).await)
        })
    }
}
