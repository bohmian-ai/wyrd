//! Thin napi projection of the Rust-owned Card registry and offline `WyrdState`.
//!
//! Every operation delegates to `wyrd_client`; this module only parses Node
//! strings into Wyrd types and projects results through
//! [`NativeLifecycleResult`], so failures keep their catalog metadata.

use std::path::{Path, PathBuf};
use std::result::Result as StdResult;

use napi::Env;
use napi::Result;
use napi::bindgen_prelude::PromiseRaw;
use napi_derive::napi;
use serde::Serialize;
use wyrd_benchmark::{Cohort, Observation};
use wyrd_client::cards::{
    BundleMode, CardKind, CardLookupRequest, CardSelector, Cards, Declarable, ListCardsRequest,
    ListRepositoriesRequest, RelatedCardsRequest, RequirementSelection,
};
use wyrd_client::observe::Run;
use wyrd_client::state::{ConfigureOptions, DeclareOptions, TelemetryFlushFailure, WyrdState};
use wyrd_client::verify::Submission;
use wyrd_spec::envelope::Card;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardName;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::protected::{ProtectedExecutionRequest, ProtectedVerifierSelection};
use wyrd_spec::reference::{CardRef, CardRefParseError};
use wyrd_spec::verification::execution::RequirementHistoryRequest;
use wyrd_spec::{Prompt, ResponseType};

/// The benchmark boundary of one `verify` through this addon: from the napi
/// call's entry, its JavaScript arguments already converted, until its
/// result is built for conversion back to JavaScript, with components
/// `dispatch` (until the spawned future first runs), `input` (input
/// projection), `core` (the shared client's `verify`, its `client.verify`
/// root nested inside), and `output` (the result projection). The napi
/// argument and return conversions and the JavaScript wrapper lie outside
/// it. A stateless no-op outside `bench` builds.
const SDK_VERIFY: &str = "sdk.verify";

use crate::authoring::NativeAuthored;
use crate::client::{NativeWyrdClient, NativeWyrdClientResult};
use crate::verification::{NativeSubmission, NativeVerifierInput};
use crate::{NativeAbort, NativeLifecycleResult, NativeTableConfig, NativeWyrdError};

/// Tenant-scoped Card registry handle over the shared `wyrd_client` Cards.
#[napi]
pub struct NativeCards {
    /// Shared registry handle owning transport, authentication, and storage.
    cards: Cards,
}

/// Parse a typed request without exposing deserialization errors as transport failures.
fn protected_request<T: serde::de::DeserializeOwned>(value: &str) -> StdResult<T, WyrdError> {
    serde_json::from_str(value).map_err(|error| WyrdError::Validation {
        message: error.to_string(),
        details: serde_json::json!({"field": "request"}),
    })
}

/// Closed result of connecting one Card registry handle: the handle or a
/// catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeCardsConnection {
    /// Connected handle when the connection succeeded.
    pub handle: Option<NativeCards>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

/// Closed result of declaring one Card file into a state: the ready state or
/// a catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeWyrdStateDeclaration {
    /// Ready state when the declaration, pull, and load succeeded.
    pub state: Option<NativeWyrdState>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

#[napi]
impl NativeWyrdClient {
    /// Connects one Card registry handle that calls the server as this client.
    ///
    /// Completes any credential exchange this client requires before
    /// resolving, as `Cards::connect_with` does; the public TypeScript
    /// `Cards.connect` passes the caller's client or the ambient one. A refused
    /// or unreachable exchange is returned as catalog metadata.
    ///
    /// # Errors
    ///
    /// Never returns a napi error; failures are carried in the result.
    #[napi]
    pub fn cards<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeCardsConnection>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            Ok(match Cards::connect_with(&client).await {
                Ok(cards) => NativeCardsConnection {
                    handle: Some(NativeCards { cards }),
                    error: None,
                },
                Err(error) => NativeCardsConnection {
                    handle: None,
                    error: Some(NativeWyrdError::from_wyrd(&error)),
                },
            })
        })
    }

    /// Declares one Card file and resolves to the ready state of its graph,
    /// as `WyrdState::declare_with` does, with every call run as this client.
    ///
    /// # Arguments
    ///
    /// * `path` - The root Service Card file.
    /// * `bundle_dir` - A caller-owned directory the bundle is published to
    ///   and kept in; omitted, the bundle stays private to the state.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the promise cannot be created; load,
    /// validation, publication, and registry failures are carried in the
    /// result.
    ///
    /// # Cancellation
    ///
    /// The declaration runs on the shared runtime once the promise exists;
    /// ignoring the promise does not stop it. Nothing is rolled back: every
    /// Artifact published before a failure stays registered, as the shared
    /// declaration documents, and a retry is a new call under the
    /// registry's ordinary version rules.
    #[napi]
    pub fn declare_wyrd_state<'env>(
        &self,
        env: &'env Env,
        path: String,
        bundle_dir: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeWyrdStateDeclaration>> {
        self.declared_state(env, Declarable::Path(PathBuf::from(path)), bundle_dir)
    }

    /// Declares one authored Card graph, publishing its local Artifacts
    /// first, and resolves to the ready state of its graph, as
    /// `WyrdState::declare_with` does, with every call run as this client.
    ///
    /// # Arguments
    ///
    /// * `card` - The root authored Card, copied as it is now.
    /// * `bundle_dir` - As [`Self::declare_wyrd_state`].
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when `card` is not a Card and a napi error when
    /// the promise cannot be created; validation, publication, and registry
    /// failures are carried in the result.
    ///
    /// # Cancellation
    ///
    /// The declaration runs on the shared runtime once the promise exists;
    /// ignoring the promise does not stop it. Nothing is rolled back: every
    /// Artifact published before a failure stays registered, as the shared
    /// declaration documents, and a retry is a new call under the
    /// registry's ordinary version rules.
    #[napi]
    pub fn declare_authored_wyrd_state<'env>(
        &self,
        env: &'env Env,
        card: &NativeAuthored,
        bundle_dir: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeWyrdStateDeclaration>> {
        let card = card.declarable()?;
        self.declared_state(env, Declarable::Card(Box::new(card)), bundle_dir)
    }

    /// Loads and validates one Card bundle whose server calls run as this
    /// client.
    ///
    /// The state's identity is fixed here: Bifrost startup and every verify
    /// go through this client, and the ambient configuration is never read.
    ///
    /// # Arguments
    ///
    /// * `path` - The Card bundle directory.
    #[napi]
    pub fn open_wyrd_state(&self, path: String) -> NativeWyrdState {
        NativeWyrdState {
            state: WyrdState::from_path_with(path, self.client.clone()),
        }
    }
}

impl NativeWyrdClient {
    /// Declare `input` as this client and resolve to the ready state of its
    /// graph, or the catalog failure, through `WyrdState::declare_with`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the promise cannot be created; every
    /// declaration failure is carried in the result.
    ///
    /// # Cancellation
    ///
    /// The declaration runs on the shared runtime once the promise exists;
    /// ignoring the promise does not stop it. Nothing is rolled back: every
    /// Artifact published before a failure stays registered, as the shared
    /// declaration documents, and a retry is a new call under the
    /// registry's ordinary version rules.
    fn declared_state<'env>(
        &self,
        env: &'env Env,
        input: Declarable<'static>,
        bundle_dir: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeWyrdStateDeclaration>> {
        let options = DeclareOptions {
            client: Some(self.client.clone()),
            bundle_dir: bundle_dir.map(PathBuf::from),
        };
        crate::trace::spawn(env, async move {
            Ok(
                match Box::pin(WyrdState::declare_with(input, options)).await {
                    Ok(state) => NativeWyrdStateDeclaration {
                        state: Some(NativeWyrdState { state: Ok(state) }),
                        error: None,
                    },
                    Err(error) => NativeWyrdStateDeclaration {
                        state: None,
                        error: Some(NativeWyrdError::from_wyrd(&error)),
                    },
                },
            )
        })
    }
}

#[napi]
impl NativeCards {
    /// Declares one authored Card graph through the shared
    /// `Cards::declare`: its local Artifacts are published first, each as
    /// its own sole submission, then the graph that references their exact
    /// versions.
    ///
    /// # Arguments
    ///
    /// * `card` - The root authored Card, copied as it is now.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when `card` is not a Card, and a napi error when
    /// the promise cannot be created or the receipt cannot be serialized;
    /// validation, upload, and registry failures are returned in the result.
    ///
    /// # Cancellation
    ///
    /// The declaration runs on the shared runtime once the promise exists;
    /// ignoring the promise does not stop it. Nothing is rolled back: every
    /// Artifact published before a failure stays registered, as the shared
    /// declaration documents, and a retry is a new call under the
    /// registry's ordinary version rules.
    #[napi]
    pub fn declare<'env>(
        &self,
        env: &'env Env,
        card: &NativeAuthored,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let card = card.declarable()?;
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(Box::pin(cards.declare(card)).await)
        })
    }

    /// Loads one Card tree from disk and declares it as a composite.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the promise cannot be created or the
    /// receipt cannot be serialized; load, validation, and registry failures
    /// are returned in the result.
    ///
    /// # Cancellation
    ///
    /// The declaration runs on the shared runtime once the promise exists;
    /// ignoring the promise does not stop it. Nothing is rolled back: every
    /// Artifact published before a failure stays registered, as the shared
    /// declaration documents, and a retry is a new call under the
    /// registry's ordinary version rules.
    #[napi]
    pub fn declare_from_path<'env>(
        &self,
        env: &'env Env,
        path: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(
                Box::pin(cards.declare_from_path(Path::new(&path))).await,
            )
        })
    }

    /// Publishes one file or directory as an Artifact Card through the shared
    /// `Cards::upload_artifact`, resolving its exact Active reference.
    ///
    /// # Arguments
    ///
    /// * `source` - The regular file or directory to publish.
    /// * `metadata_json` - The serialized Card `Metadata`.
    /// * `spec_json` - The serialized `ArtifactSpec`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the reference cannot be serialized;
    /// malformed metadata or spec (`WYRD_SPEC_400_VALIDATION`), preparation,
    /// and registry failures are returned in the result.
    #[napi]
    pub fn upload_artifact<'env>(
        &self,
        env: &'env Env,
        source: String,
        metadata_json: String,
        spec_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let invalid = |field: &str, error: serde_json::Error| WyrdError::Validation {
                message: format!("{field} is invalid: {error}"),
                details: serde_json::json!({ "field": field }),
            };
            let parsed = (
                serde_json::from_str(&metadata_json).map_err(|error| invalid("metadata", error)),
                serde_json::from_str(&spec_json).map_err(|error| invalid("spec", error)),
            );
            let result = match parsed {
                (Ok(metadata), Ok(spec)) => {
                    Box::pin(cards.upload_artifact(&source, metadata, spec)).await
                }
                (Err(error), _) | (_, Err(error)) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Counts the caller's readable Card versions per kind and returns the
    /// newest registrations.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the inventory cannot be serialized; an
    /// authorization or registry failure is returned in the result.
    #[napi]
    pub fn inventory<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(cards.inventory().await)
        })
    }

    /// Reads many Cards by exact ref or UID in one request.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed request, authorization or registry failure is returned in
    /// the result.
    #[napi]
    pub fn lookup<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match serde_json::from_str::<CardLookupRequest>(&request_json) {
                Ok(request) => cards.lookup(&request).await,
                Err(error) => Err(WyrdError::Validation {
                    message: error.to_string(),
                    details: serde_json::json!({ "field": "request" }),
                }),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Resolves an exact requirement selection through the shared client.
    ///
    /// # Errors
    /// Returns a napi error if the result cannot be projected.
    #[napi]
    pub fn resolve_requirements<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match serde_json::from_str::<RequirementSelection>(&request_json) {
                Ok(request) => cards.resolve_requirements(&request).await,
                Err(error) => Err(WyrdError::Validation {
                    message: error.to_string(),
                    details: serde_json::json!({ "field": "request" }),
                }),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Read a page of actual rule invocations.
    #[napi]
    pub fn requirement_history<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match protected_request::<RequirementHistoryRequest>(&request_json) {
                Ok(request) => cards.requirement_history(&request).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Publish or revoke a protected Verifier.
    #[napi]
    pub fn change_protected<'env>(
        &self,
        env: &'env Env,
        selection_json: String,
        publish: bool,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match protected_request::<ProtectedVerifierSelection>(&selection_json) {
                Ok(selection) if publish => cards.publish_protected(&selection.verifier).await,
                Ok(selection) => cards.revoke_protected(&selection.verifier).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Inspect the private root with an explicit inspector grant.
    #[napi]
    pub fn inspect_protected<'env>(
        &self,
        env: &'env Env,
        selection_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match protected_request::<ProtectedVerifierSelection>(&selection_json) {
                Ok(selection) => cards.inspect_protected(&selection.verifier).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Execute a protected Verifier using inline evidence.
    #[napi]
    pub fn execute_protected<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match protected_request::<ProtectedExecutionRequest>(&request_json) {
                Ok(request) => cards.execute_protected(&request).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Read an approved protected result under current grants.
    #[napi]
    pub fn protected_result<'env>(
        &self,
        env: &'env Env,
        execution_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match execution_id.parse::<ExecutionId>() {
                Ok(id) => cards.protected_result(id).await,
                Err(error) => Err(WyrdError::Validation {
                    message: error.to_string(),
                    details: serde_json::json!({"field":"execution_id"}),
                }),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Reads one page of the Cards related to one exact Card.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the page cannot be serialized; a
    /// malformed request, authorization or registry failure is returned in
    /// the result.
    #[napi]
    pub fn related<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match serde_json::from_str::<RelatedCardsRequest>(&request_json) {
                Ok(request) => cards.related(&request).await,
                Err(error) => Err(WyrdError::Validation {
                    message: error.to_string(),
                    details: serde_json::json!({ "field": "request" }),
                }),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Lists one page of Repository families with their selection, access
    /// and binding count.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the page cannot be serialized; a
    /// malformed request, authorization or registry failure is returned in
    /// the result.
    #[napi]
    pub fn repositories<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match serde_json::from_str::<ListRepositoriesRequest>(&request_json) {
                Ok(request) => cards.repositories(&request).await,
                Err(error) => Err(WyrdError::Validation {
                    message: error.to_string(),
                    details: serde_json::json!({ "field": "request" }),
                }),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Lists the server inventory of one Card by exact reference.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the inventory cannot be serialized; an
    /// invalid reference or registry failure is returned in the result.
    #[napi]
    pub fn list_artifacts<'env>(
        &self,
        env: &'env Env,
        card_ref: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match parse_card_ref(&card_ref) {
                Ok(card_ref) => cards.list_artifacts(CardSelector::exact(card_ref)).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Fetches one Card envelope by exact reference.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the envelope cannot be serialized; an
    /// invalid reference or registry failure is returned in the result.
    #[napi]
    pub fn get<'env>(
        &self,
        env: &'env Env,
        card_ref: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match parse_card_ref(&card_ref) {
                Ok(card_ref) => cards.get(CardSelector::exact(card_ref)).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Lists metadata-only Card summaries for one serialized list request.
    ///
    /// Aborting `abort` before the page arrives drops the pending request, so
    /// the server sees it closed, and resolves `null`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the page cannot be serialized; a
    /// malformed request or registry failure is returned in the result.
    #[napi]
    pub fn list<'env>(
        &self,
        env: &'env Env,
        request_json: String,
        abort: Option<&NativeAbort>,
    ) -> napi::Result<PromiseRaw<'env, Option<NativeLifecycleResult>>> {
        let cards = self.cards.clone();
        let aborted = NativeAbort::watch(abort);
        crate::trace::spawn(env, async move {
            let list = async move {
                match serde_json::from_str::<ListCardsRequest>(&request_json) {
                    Ok(request) => cards.list(request).await,
                    Err(error) => Err(WyrdError::Validation {
                        message: error.to_string(),
                        details: serde_json::json!({ "field": "request" }),
                    }),
                }
            };
            aborted
                .or_run(list)
                .await
                .map(NativeLifecycleResult::outcome)
                .transpose()
        })
    }

    /// Resolves the latest Active version of one named Card to its exact
    /// reference.
    ///
    /// # Arguments
    ///
    /// * `kind` - The Card kind, such as `Model`.
    /// * `name` - The Card name.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the reference cannot be serialized; a
    /// malformed kind or name (`WYRD_SPEC_400_VALIDATION`), no Active
    /// version, and registry failures are returned in the result.
    #[napi]
    pub fn resolve_latest<'env>(
        &self,
        env: &'env Env,
        kind: String,
        name: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let invalid = |field: &str, error: &dyn std::fmt::Display| WyrdError::Validation {
                message: format!("{field} is invalid: {error}"),
                details: serde_json::json!({ "field": field }),
            };
            let parsed = (
                serde_json::from_value::<CardKind>(serde_json::Value::String(kind))
                    .map_err(|error| invalid("kind", &error)),
                CardName::new(name).map_err(|error| invalid("name", &error)),
            );
            let result = match parsed {
                (Ok(kind), Ok(name)) => cards.resolve_latest(kind, name).await,
                (Err(error), _) | (_, Err(error)) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Pulls one Card graph into a published local bundle.
    ///
    /// `metadata_only` skips artifact payload downloads. A failed pull
    /// never publishes a partial bundle.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the summary cannot be serialized; graph,
    /// destination, and transfer failures are returned in the result.
    #[napi]
    pub fn pull<'env>(
        &self,
        env: &'env Env,
        card_ref: String,
        destination: String,
        metadata_only: bool,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let mode = if metadata_only {
                BundleMode::MetadataOnly
            } else {
                BundleMode::Complete
            };
            let result = match parse_card_ref(&card_ref) {
                Ok(card_ref) => {
                    Box::pin(cards.pull(CardSelector::exact(card_ref), &destination, mode)).await
                }
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Soft-deletes one Card by exact reference.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the result cannot be projected; an
    /// invalid reference or registry failure is returned in the result.
    #[napi]
    pub fn delete<'env>(
        &self,
        env: &'env Env,
        card_ref: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let cards = self.cards.clone();
        crate::trace::spawn(env, async move {
            let result = match parse_card_ref(&card_ref) {
                Ok(card_ref) => cards.delete(CardSelector::exact(card_ref)).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }
}

/// Offline Card bundle view over the shared `wyrd_client` `WyrdState`.
///
/// The open result is retained so an invalid bundle surfaces its catalog error
/// on the first read instead of as an untyped constructor failure.
#[napi]
pub struct NativeWyrdState {
    /// Validated state, or the stable error that rejected the bundle.
    state: StdResult<WyrdState, WyrdError>,
}

/// Loads and validates one Card bundle without contacting Wyrd.
///
/// The state resolves the ambient client once, at its first server call, and
/// keeps it; [`NativeWyrdClient::open_wyrd_state`] fixes the client instead.
#[napi]
pub fn open_wyrd_state(path: String) -> NativeWyrdState {
    NativeWyrdState {
        state: WyrdState::from_path(path),
    }
}

/// The catalog refusal `WyrdState.configure` throws when a global tracer
/// provider is already registered, so its title and remediation come from the
/// one Rust catalog.
#[napi]
pub fn telemetry_provider_exists() -> NativeWyrdError {
    NativeWyrdError::from_wyrd(&WyrdError::SdkTelemetryProviderExists {
        message: "an OpenTelemetry tracer provider is already installed".to_owned(),
        details: serde_json::json!({}),
    })
}

/// The catalog error `WyrdState.flush` and `WyrdState.shutdown` throw when the
/// tracer provider `configure` installed did not flush, built by the
/// shared [`TelemetryFlushFailure`] so Python and TypeScript report the same
/// code and details. `cause` is payload-free; `native_code` is the stable code
/// of a native drain that also failed.
#[napi]
pub fn telemetry_flush_error(
    timed_out: bool,
    cause: String,
    native_code: Option<String>,
) -> NativeWyrdError {
    let failure = if timed_out {
        TelemetryFlushFailure::timeout(cause)
    } else {
        TelemetryFlushFailure::failed(cause)
    };
    NativeWyrdError::from_wyrd(&failure.into_error(native_code.as_deref()))
}

/// The explicit fields `WyrdState.configure` fixes; omitted ones default.
#[napi(object)]
pub struct NativeConfigureOptions {
    /// The loaded Service's name, which must match it.
    pub service_name: Option<String>,
    /// The loaded Service's exact version, which must match it.
    pub service_version: Option<String>,
    /// The deployment environment correlation tag copied onto rows; it never
    /// selects or refuses execution.
    pub deployment_environment: Option<String>,
}

#[napi]
impl NativeWyrdState {
    /// Fixes the state's Service release and deployment environment before
    /// first use, as `WyrdState::configure` does; local, with no IO.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the result cannot be serialized; the
    /// frozen and invalid-field refusals are returned in the result.
    #[napi]
    pub fn configure(&self, options: NativeConfigureOptions) -> Result<NativeLifecycleResult> {
        self.read(|state| {
            NativeLifecycleResult::outcome(state.configure(ConfigureOptions {
                service_name: options.service_name,
                service_version: options.service_version,
                deployment_environment: options.deployment_environment,
            }))
        })
    }

    /// The configured deployment environment correlation tag, or `null` when
    /// none is set; reading it fixes an unconfigured state's defaults.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the value cannot be serialized.
    #[napi]
    pub fn deployment_environment(&self) -> Result<NativeLifecycleResult> {
        self.read(|state| NativeLifecycleResult::outcome(Ok(state.deployment_environment())))
    }
    /// The client this state's server calls run as, resolving the ambient one
    /// once on first use, so a telemetry exporter authenticates as the state.
    #[napi]
    pub fn client(&self) -> NativeWyrdClientResult {
        match &self.state {
            Ok(state) => NativeWyrdClientResult::from_outcome(state.client().cloned()),
            Err(error) => NativeWyrdClientResult {
                client: None,
                error: Some(NativeWyrdError::from_wyrd(error)),
            },
        }
    }

    /// Returns the exact root Card reference.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the reference cannot be serialized.
    #[napi]
    pub fn root_ref(&self) -> Result<NativeLifecycleResult> {
        self.read(|state| NativeLifecycleResult::outcome(Ok(state.root_ref())))
    }

    /// Returns the stored envelope of the root Card the bundle was pulled
    /// from.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the envelope cannot be serialized.
    #[napi]
    pub fn service(&self) -> Result<NativeLifecycleResult> {
        self.read(|state| NativeLifecycleResult::outcome(Ok(state.service())))
    }

    /// Returns every persisted alias in stable sorted order.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the aliases cannot be serialized.
    #[napi]
    pub fn aliases(&self) -> Result<NativeLifecycleResult> {
        self.read(|state| NativeLifecycleResult::outcome(Ok(state.aliases().collect::<Vec<_>>())))
    }

    /// Resolves an alias to its stored Card envelope.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the envelope cannot be serialized.
    #[napi]
    pub fn card(&self, alias: String) -> Result<NativeLifecycleResult> {
        let result = self.read(|state| NativeLifecycleResult::outcome(state.card(&alias)));
        drop(alias);
        result
    }

    /// Resolves an alias to its exact Card reference.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the reference cannot be serialized.
    #[napi]
    pub fn card_ref(&self, alias: String) -> Result<NativeLifecycleResult> {
        let result = self.read(|state| NativeLifecycleResult::outcome(state.card_ref(&alias)));
        drop(alias);
        result
    }

    /// Returns the stored envelope of the Verifier Card an alias names.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the envelope cannot be serialized; an
    /// unknown alias and another kind are returned in the result.
    #[napi]
    pub fn verifier(&self, alias: String) -> Result<NativeLifecycleResult> {
        self.read(|state| {
            NativeLifecycleResult::outcome(state.verifier(&alias).and_then(|_| state.card(&alias)))
        })
    }

    /// Returns the stored envelope of the Agent Card an alias names, with
    /// the exact Prompt reference it pins and that Prompt's stored envelope
    /// and derived metadata.
    ///
    /// The Prompt is the one the shared state's hydrated Agent resolves, so
    /// the wrapper navigates without resolving the relationship itself.
    ///
    /// # Errors
    ///
    /// As [`NativeWyrdState::verifier`].
    #[napi]
    pub fn agent(&self, alias: String) -> Result<NativeLifecycleResult> {
        self.read(|state| NativeLifecycleResult::outcome(hydrated_agent(state, &alias)))
    }

    /// Returns the stored envelope of the Prompt Card an alias names, with
    /// the metadata the shared state's hydrated Prompt derives from it.
    ///
    /// # Errors
    ///
    /// As [`NativeWyrdState::verifier`].
    #[napi]
    pub fn prompt(&self, alias: String) -> Result<NativeLifecycleResult> {
        self.read(|state| {
            NativeLifecycleResult::outcome(state.prompt(&alias).and_then(|prompt| {
                Ok(hydrated_prompt(
                    state.card(&alias)?,
                    &prompt.metadata.prompt,
                ))
            }))
        })
    }

    /// Returns the stored envelope of the Model Card an alias names.
    ///
    /// # Errors
    ///
    /// As [`NativeWyrdState::verifier`].
    #[napi]
    pub fn model(&self, alias: String) -> Result<NativeLifecycleResult> {
        self.read(|state| {
            NativeLifecycleResult::outcome(state.model(&alias).and_then(|_| state.card(&alias)))
        })
    }

    /// Returns the stored envelope of the Data Card an alias names.
    ///
    /// # Errors
    ///
    /// As [`NativeWyrdState::verifier`].
    #[napi]
    pub fn data(&self, alias: String) -> Result<NativeLifecycleResult> {
        self.read(|state| {
            NativeLifecycleResult::outcome(state.data(&alias).and_then(|_| state.card(&alias)))
        })
    }

    /// Connects this state's one Bifrost writer and describes the fixed tables.
    ///
    /// Runs as the state's client: the one it was opened with, else the
    /// ambient client it resolves once. Startup describes both fixed
    /// observation tables before succeeding, so a run can never enqueue
    /// against a missing, unauthorized, or incompatible system table.
    ///
    /// # Arguments
    ///
    /// * `table` - The serialized active write table, or `None` for none.
    /// * `client_byte_limit_bytes` - The handle-wide ingestion byte budget, or
    ///   `None` for the 256 MiB default.
    ///
    /// # Errors
    ///
    /// Returns a napi error when `table` is not one serialized `TableConfig`;
    /// a second start, a closed state, and credential, byte-budget, dial, and
    /// fixed-table failures are returned in [`NativeLifecycleResult`].
    #[napi]
    pub fn start_bifrost<'env>(
        &self,
        env: &'env Env,
        table: Option<NativeTableConfig>,
        client_byte_limit_bytes: Option<i64>,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let state = self.state.clone();
        crate::trace::spawn(env, async move {
            let state = match &state {
                Ok(state) => state,
                Err(error) => return Ok(NativeLifecycleResult::from_wyrd(error)),
            };
            let table = table.map(|table| table.parse()).transpose()?;
            NativeLifecycleResult::outcome(
                Box::pin(state.start_bifrost_with_config(
                    table,
                    crate::queue_config(client_byte_limit_bytes),
                ))
                .await,
            )
        })
    }

    /// Binds the registered `<namespace>.<name>` table as the active table a
    /// run's default write targets, describing it first.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the outcome cannot be projected; the
    /// lifecycle refusals and the describe error are returned in
    /// [`NativeLifecycleResult`].
    #[napi]
    pub fn use_table_by_name<'env>(
        &self,
        env: &'env Env,
        table: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let state = self.state.clone();
        crate::trace::spawn(env, async move {
            let state = match &state {
                Ok(state) => state,
                Err(error) => return Ok(NativeLifecycleResult::from_wyrd(error)),
            };
            NativeLifecycleResult::outcome(Box::pin(state.use_table_by_name(&table)).await)
        })
    }

    /// Opens one invocation over this state, targeting `alias` or the root Service.
    ///
    /// Local only: no network IO, no server-side Run resource, and no Verifier
    /// execution. An `alias` resolves in the hydrated graph before the run
    /// mints its `run_id`; an unknown alias is returned as the outcome's
    /// `WYRD_SDK_404_UNKNOWN_ALIAS` error and nothing is opened.
    #[napi]
    pub fn run(&self, alias: Option<String>) -> NativeRunOpen {
        NativeRunOpen::outcome(match (&self.state, alias) {
            (Ok(state), Some(alias)) => state.run_for_card(&alias),
            (Ok(state), None) => Ok(state.run()),
            (Err(error), _) => Err(error.clone()),
        })
    }

    /// Drains every producer of this state's writer without closing it.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the outcome cannot be projected; the
    /// lifecycle refusals and the first producer or sink failure are returned in
    /// [`NativeLifecycleResult`].
    #[napi]
    pub fn flush<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let state = self.state.clone();
        crate::trace::spawn(env, async move {
            match &state {
                Ok(state) => NativeLifecycleResult::outcome(Box::pin(state.flush()).await),
                Err(error) => Ok(NativeLifecycleResult::from_wyrd(error)),
            }
        })
    }

    /// Drains every producer of this state's writer and closes it to writes.
    ///
    /// Graceful shutdown is the durability barrier: queue admission is not a
    /// Scribe acknowledgement. After an ambiguous failure, retry `shutdown` on
    /// the same state rather than replacing the writer.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the outcome cannot be projected; the first
    /// producer or sink failure is returned in [`NativeLifecycleResult`].
    #[napi]
    pub fn shutdown<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let state = self.state.clone();
        crate::trace::spawn(env, async move {
            match &state {
                Ok(state) => NativeLifecycleResult::outcome(Box::pin(state.shutdown()).await),
                Err(error) => Ok(NativeLifecycleResult::from_wyrd(error)),
            }
        })
    }
}

impl NativeWyrdState {
    /// Runs one projection against the validated state, or returns the stored
    /// open failure unchanged.
    ///
    /// # Errors
    ///
    /// Returns the projection's napi error.
    fn read(
        &self,
        project: impl FnOnce(&WyrdState) -> Result<NativeLifecycleResult>,
    ) -> Result<NativeLifecycleResult> {
        match &self.state {
            Ok(state) => project(state),
            Err(error) => Ok(NativeLifecycleResult::from_wyrd(error)),
        }
    }
}

/// Projects the Agent an alias names as its stored envelope, the exact
/// Prompt reference it pins, and that Prompt's [`hydrated_prompt`]
/// projection.
///
/// # Errors
///
/// Returns the unknown-alias, kind-mismatch, or invalid-bundle error the
/// shared state's Agent lookup reports, or an invalid-bundle error when the
/// resolved Prompt has no stored envelope.
fn hydrated_agent<'a>(
    state: &'a WyrdState,
    alias: &str,
) -> StdResult<HydratedAgentProjection<'a>, WyrdError> {
    let agent = state.agent(alias)?;
    let prompt_key = agent.prompt_ref().to_string();
    let prompt = state
        .cards()
        .find_map(|(key, card)| (key == prompt_key).then_some(card))
        .ok_or_else(|| WyrdError::SdkInvalidStateBundle {
            message: "Agent prompt target has no stored envelope".to_owned(),
            details: serde_json::json!({ "alias": alias, "card_ref": agent.prompt_ref() }),
        })?;
    Ok(HydratedAgentProjection {
        card: state.card(alias)?,
        prompt_ref: agent.prompt_ref(),
        prompt: hydrated_prompt(prompt, &agent.prompt().metadata.prompt),
    })
}

/// The borrowed JSON projection of a hydrated Agent, serialized once into
/// the native result.
#[derive(Serialize)]
struct HydratedAgentProjection<'a> {
    /// The Agent's stored envelope.
    card: &'a Card,
    /// The exact Prompt reference the Agent pins.
    prompt_ref: &'a CardRef,
    /// That Prompt's projection.
    prompt: HydratedPromptProjection<'a>,
}

/// Projects a hydrated Prompt as its stored envelope plus the text variables,
/// media variables, and response schema and name the shared runtime Prompt
/// derives; a plain-text Prompt has a null schema and name.
///
/// The derived values are read, never recomputed, so TypeScript reports
/// exactly what the Rust and Python surfaces report.
fn hydrated_prompt<'a>(card: &'a Card, prompt: &'a Prompt) -> HydratedPromptProjection<'a> {
    let (response_schema, response_schema_name) = match &prompt.response_type {
        ResponseType::JsonSchema { name, schema } => (Some(&**schema), Some(name.as_str())),
        ResponseType::Text => (None, None),
    };
    HydratedPromptProjection {
        card,
        variables: &prompt.variables,
        media_variables: &prompt.media_variables,
        response_schema,
        response_schema_name,
    }
}

/// The borrowed JSON projection of a hydrated Prompt, serialized once into
/// the native result.
#[derive(Serialize)]
struct HydratedPromptProjection<'a> {
    /// The Prompt's stored envelope.
    card: &'a Card,
    /// Text placeholder names the Prompt requires.
    variables: &'a [String],
    /// Media placeholder names the Prompt requires.
    media_variables: &'a [String],
    /// The response JSON Schema, or null for a plain-text Prompt.
    response_schema: Option<&'a serde_json::Value>,
    /// The response schema name, or null for a plain-text Prompt.
    response_schema_name: Option<&'a str>,
}

/// Parses a Card reference passed as its text form or serialized JSON object.
///
/// # Errors
///
/// Returns the stable validation error when neither form parses.
pub(crate) fn parse_card_ref(value: &str) -> StdResult<CardRef, WyrdError> {
    let parsed = if value.starts_with('{') {
        serde_json::from_str(value).map_err(|error| error.to_string())
    } else {
        value
            .parse()
            .map_err(|error: CardRefParseError| error.to_string())
    };
    parsed.map_err(|message| WyrdError::Validation {
        message,
        details: serde_json::json!({ "field": "card_ref" }),
    })
}

/// Closed result of opening one scoped run: a run handle or a catalog error.
///
/// Opening cannot be projected through [`NativeLifecycleResult`] because the run
/// is a native class rather than a serializable value, so it carries either a
/// run handle or a catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeRunOpen {
    /// The scoped run when the bundle and alias resolved.
    pub run: Option<NativeRun>,
    /// The stable failure that rejected the bundle or the alias.
    pub error: Option<NativeWyrdError>,
}

impl NativeRunOpen {
    /// Project one native open outcome into the closed napi result.
    fn outcome(result: StdResult<Run, WyrdError>) -> Self {
        match result {
            Ok(run) => Self {
                run: Some(NativeRun { run }),
                error: None,
            },
            Err(error) => Self {
                run: None,
                error: Some(NativeWyrdError::from_wyrd(&error)),
            },
        }
    }
}

/// One invocation, or one Card-scoped view of it, over the shared `Run`.
///
/// Every emit delegates to `wyrd_client::observe`; this wrapper only carries
/// Node strings across the boundary so the three SDKs share one projection.
#[napi]
pub struct NativeRun {
    /// The native view whose subject and invocation every emit correlates to.
    run: Run,
}

#[napi]
impl NativeRun {
    /// The `UUIDv7` invocation identity this run and every view of it shares.
    #[napi(getter)]
    pub fn run_id(&self) -> String {
        self.run.run_id().as_str().to_owned()
    }

    /// The alias this view was opened with.
    #[napi(getter)]
    pub fn alias(&self) -> String {
        self.run.alias().to_owned()
    }

    /// The UID of this view's subject Card, which `Run.scope` stamps on
    /// spans as `wyrd.card_uid`.
    #[napi(getter)]
    pub fn subject_uid(&self) -> String {
        self.run.subject_uid().as_str().to_owned()
    }

    /// An immutable sibling view scoped to a registered alias.
    #[napi]
    pub fn for_card(&self, alias: String) -> NativeRunOpen {
        NativeRunOpen::outcome(self.run.for_card(&alias))
    }

    /// Executes a bound Verifier now on slot values and returns its
    /// result, carrying the caller's optional `group_id`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the outcome cannot be projected; input
    /// refusals, a Window Verifier, and the server's refusals are returned in
    /// [`NativeLifecycleResult`].
    #[napi]
    pub fn verify<'env>(
        &self,
        env: &'env Env,
        verifier: String,
        inputs: Vec<NativeVerifierInput>,
        group_id: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let mut observation = Observation::start(SDK_VERIFY, || Cohort::NONE);
        let entered = observation.now();
        let run = self.run.clone();
        crate::trace::spawn(env, async move {
            observation.since("dispatch", entered);
            let started = observation.now();
            let prepared = crate::verification::inputs(inputs)
                .and_then(|inputs| Ok((inputs, run.observe().grouped(group_id.as_deref())?)));
            observation.since("input", started);
            let started = observation.now();
            let result = match prepared {
                Ok((inputs, observe)) => Box::pin(observe.verify(&verifier, inputs)).await,
                Err(error) => Err(error),
            };
            observation.since("core", started);
            let started = observation.now();
            let failed = result.is_err();
            let outcome = NativeLifecycleResult::outcome(result);
            observation.since("output", started);
            observation.finish(if failed || outcome.is_err() {
                wyrd_benchmark::ERROR
            } else {
                wyrd_benchmark::SUCCESS
            });
            outcome
        })
    }

    /// Submits slot values: Window samples are recorded now on the
    /// JavaScript thread when the state's writer is running, and otherwise
    /// after the first sample starts it; either way each sample's
    /// `bifrost.enqueue` PRODUCER span is opened now, in Node's tracer. Run evidence is
    /// queued for one execution carrying the caller's optional `group_id`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the outcome cannot be projected; input
    /// refusals and the server's refusals are returned in [`NativeSubmission`].
    #[napi]
    pub fn submit<'env>(
        &self,
        env: &'env Env,
        verifier: String,
        inputs: Vec<NativeVerifierInput>,
        group_id: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeSubmission>> {
        let run = self.run.clone();
        let staged = crate::verification::inputs(inputs).and_then(|inputs| {
            let observe = run.observe().grouped(group_id.as_deref())?;
            crate::trace::traced(*env, || observe.stage(&verifier, inputs))
        });
        crate::trace::spawn(env, async move {
            let result = match staged {
                Ok(None) => Ok(Submission::Recorded),
                Ok(Some(staged)) => Box::pin(run.observe().enqueue_staged(staged)).await,
                Err(error) => Err(error),
            };
            Ok(NativeSubmission::outcome(result))
        })
    }

    /// Buffers one row for a registered `bifrost.datasets` table.
    ///
    /// Asynchronous because the first call for a table describes it; later calls
    /// reuse the cached schema and producer. Resolving is buffered submission;
    /// state shutdown drains it.
    ///
    /// The write runs as a spawned task that owns a clone of the Run, so
    /// discarding the returned promise does not cancel it: the row may still
    /// be admitted. A successful outcome admitted exactly one row, so repeating
    /// it writes another; a refused outcome admitted none and may be retried.
    /// Admission and queue retries follow `RunBifrost::write_to`. `table`
    /// names the destination; `None` writes the state's active table.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the outcome cannot be projected; a
    /// reserved, unknown, or unauthorized table and the lifecycle refusals are
    /// returned in [`NativeLifecycleResult`].
    #[napi]
    pub fn write<'env>(
        &self,
        env: &'env Env,
        table: Option<String>,
        row_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run = self.run.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(
                Box::pin(run.bifrost().write_json(table.as_deref(), &row_json)).await,
            )
        })
    }
}
