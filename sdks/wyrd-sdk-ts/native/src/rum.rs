//! Thin napi projection of the Rust-owned browser RUM handle.
//!
//! Every operation delegates to `wyrd_client::rum::Rum`; this module only
//! parses Node strings and bytes into wire types and projects the server's
//! answers through [`NativeLifecycleResult`]. Validation, scoping,
//! deduplication, storage, and stack resolution stay on the server.

use std::result::Result as StdResult;

use napi::Env;
use napi::bindgen_prelude::{PromiseRaw, Uint8Array};
use napi_derive::napi;
use serde::Serialize;
use serde::de::DeserializeOwned;
use wyrd_client::rum::{
    Rum, RumApplicationName, RumApplicationPage, RumApplicationWrite, RumBatch, RumRange,
    RumSourceArtifactIdentity,
};
use wyrd_spec::error::WyrdError;

use crate::client::NativeWyrdClient;
use crate::operators::decode;
use crate::{NativeLifecycleResult, NativeWyrdError};

/// Decode one string argument named `field` as a wire identifier.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming `field` when `value` is not a
/// valid identifier of that kind.
fn identifier<T: DeserializeOwned>(field: &str, value: &str) -> StdResult<T, WyrdError> {
    serde_json::to_string(value)
        .map_err(|error| WyrdError::Validation {
            message: format!("{field} is not a string: {error}"),
            details: serde_json::json!({ "field": field }),
        })
        .and_then(|json| decode(field, &json))
}

/// Browser RUM handle over the shared `wyrd_client` handle.
#[napi]
pub struct NativeRum {
    /// Shared handle owning transport and authentication.
    rum: Rum,
}

/// Closed result of connecting one RUM handle: the handle or a catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeRumConnection {
    /// Connected handle when the connection succeeded.
    pub handle: Option<NativeRum>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

#[napi]
impl NativeWyrdClient {
    /// Connects one RUM handle that calls the server as this client.
    ///
    /// Completes any credential exchange this client requires before
    /// resolving, as `Rum::connect_with` does.
    ///
    /// # Errors
    ///
    /// Never returns a napi error; failures are carried in the result.
    #[napi]
    pub fn rum<'env>(&self, env: &'env Env) -> napi::Result<PromiseRaw<'env, NativeRumConnection>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            Ok(match Rum::connect_with(&client).await {
                Ok(rum) => NativeRumConnection {
                    handle: Some(NativeRum { rum }),
                    error: None,
                },
                Err(error) => NativeRumConnection {
                    handle: None,
                    error: Some(NativeWyrdError::from_wyrd(&error)),
                },
            })
        })
    }
}

impl NativeRum {
    /// Runs `call` with the handle and application `name` decoded, projecting
    /// its answer or the decode failure through [`NativeLifecycleResult`].
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    fn run<'env, T, F, Fut>(
        &self,
        env: &'env Env,
        name: String,
        call: F,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>>
    where
        T: Serialize + Send + 'static,
        F: FnOnce(Rum, RumApplicationName) -> StdResult<Fut, WyrdError> + Send + 'static,
        Fut: Future<Output = StdResult<T, WyrdError>> + Send,
    {
        let rum = self.rum.clone();
        crate::trace::spawn(env, async move {
            let result = match identifier::<RumApplicationName>("name", &name)
                .and_then(|name| call(rum, name))
            {
                Ok(future) => future.await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }
}

#[napi]
impl NativeRum {
    /// Creates or replaces application `name` from a serialized
    /// `RumApplicationWrite`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn put_application<'env>(
        &self,
        env: &'env Env,
        name: String,
        application_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, move |rum, name| {
            let application: RumApplicationWrite = decode("application", &application_json)?;
            Ok(async move { rum.put_application(&name, &application).await })
        })
    }

    /// Reads application `name`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn application<'env>(
        &self,
        env: &'env Env,
        name: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, |rum, name| {
            Ok(async move { rum.application(&name).await })
        })
    }

    /// Lists one page of the caller tenant's applications from a serialized
    /// `RumApplicationPage`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn applications<'env>(
        &self,
        env: &'env Env,
        page_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let rum = self.rum.clone();
        crate::trace::spawn(env, async move {
            let result = match decode::<RumApplicationPage>("page", &page_json) {
                Ok(page) => rum.applications(&page).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Deletes application `name`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn delete_application<'env>(
        &self,
        env: &'env Env,
        name: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, |rum, name| {
            Ok(async move { rum.delete_application(&name).await })
        })
    }

    /// Relays one serialized browser `RumBatch` to application `name`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the receipt cannot be serialized; a
    /// malformed batch or server refusal is returned in the result.
    #[napi]
    pub fn ingest<'env>(
        &self,
        env: &'env Env,
        name: String,
        batch_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, move |rum, name| {
            let batch: RumBatch = decode("batch", &batch_json)?;
            Ok(async move { rum.ingest(&name, &batch).await })
        })
    }

    /// Uploads one private source map of application `name` under a
    /// serialized `RumSourceArtifactIdentity`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the artifact cannot be serialized; a
    /// malformed identity or server refusal is returned in the result.
    #[napi]
    pub fn upload_source<'env>(
        &self,
        env: &'env Env,
        name: String,
        identity_json: String,
        source_map: Uint8Array,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let bytes = source_map.to_vec();
        self.run(env, name, move |rum, name| {
            let identity: RumSourceArtifactIdentity = decode("identity", &identity_json)?;
            Ok(async move { rum.upload_source(&name, &identity, bytes).await })
        })
    }

    /// Lists application `name`'s live source artifacts.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn sources<'env>(
        &self,
        env: &'env Env,
        name: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, |rum, name| {
            Ok(async move { rum.sources(&name).await })
        })
    }

    /// Deletes source artifact `artifact_id` of application `name`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn delete_source<'env>(
        &self,
        env: &'env Env,
        name: String,
        artifact_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, move |rum, name| {
            let artifact = identifier("artifact_id", &artifact_id)?;
            Ok(async move { rum.delete_source(&name, artifact).await })
        })
    }

    /// Lists application `name`'s sessions inside a serialized `RumRange`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn sessions<'env>(
        &self,
        env: &'env Env,
        name: String,
        range_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, move |rum, name| {
            let range: RumRange = decode("range", &range_json)?;
            Ok(async move { rum.sessions(&name, &range).await })
        })
    }

    /// Reads one session's ordered timeline inside a serialized `RumRange`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn session<'env>(
        &self,
        env: &'env Env,
        name: String,
        session_id: String,
        range_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, move |rum, name| {
            let session = identifier("session_id", &session_id)?;
            let range: RumRange = decode("range", &range_json)?;
            Ok(async move { rum.session(&name, session, &range).await })
        })
    }

    /// Lists application `name`'s error groups inside a serialized `RumRange`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn errors<'env>(
        &self,
        env: &'env Env,
        name: String,
        range_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, move |rum, name| {
            let range: RumRange = decode("range", &range_json)?;
            Ok(async move { rum.errors(&name, &range).await })
        })
    }

    /// Reads one error event with its mapping inside a serialized `RumRange`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn error<'env>(
        &self,
        env: &'env Env,
        name: String,
        event_id: String,
        range_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, move |rum, name| {
            let event = identifier("event_id", &event_id)?;
            let range: RumRange = decode("range", &range_json)?;
            Ok(async move { rum.error(&name, event, &range).await })
        })
    }

    /// Summarizes application `name`'s view vitals and resources inside a
    /// serialized `RumRange`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the answer cannot be serialized.
    #[napi]
    pub fn performance<'env>(
        &self,
        env: &'env Env,
        name: String,
        range_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        self.run(env, name, move |rum, name| {
            let range: RumRange = decode("range", &range_json)?;
            Ok(async move { rum.performance(&name, &range).await })
        })
    }
}
