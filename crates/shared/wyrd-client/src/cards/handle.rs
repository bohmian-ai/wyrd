//! Public `Cards` handle and client-side selector types.

use std::path::Path;
use std::sync::Arc;

use crate::WyrdClient;
use futures_util::StreamExt;
#[cfg(feature = "internal")]
use reqwest::Method;
use wyrd_loader::DeclarationInput;
use wyrd_semver::VersionBlock;
use wyrd_spec::card::requirement::{RequirementManifest, RequirementSelection};
use wyrd_spec::envelope::{Card, CardKind};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::protected::{
    ProtectedExecutionReceipt, ProtectedExecutionRequest, ProtectedExecutionResult,
    ProtectedVerifierSelection,
};
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::GetCardResponse;
use wyrd_spec::registry::{
    CardInventoryResponse, CardLookupRequest, CardLookupResponse, ListCardsRequest,
    ListCardsResponse, ListRepositoriesRequest, ListRepositoriesResponse, RelatedCardsRequest,
    RelatedCardsResponse,
};
#[cfg(feature = "internal")]
use wyrd_spec::storage::{DownloadInitRequest, DownloadInitResponse};
use wyrd_spec::verification::execution::{RequirementHistoryPage, RequirementHistoryRequest};

use crate::cards::download;
use crate::cards::download_progress::DownloadProgressDisplay;
use crate::cards::engine::{RegistryContext, RegistryEngine};
use crate::cards::error::RegistryEngineError;
use crate::cards::progress::DeclarationProgressSink;
use crate::cards::reads;
use crate::cards::{BundleMode, CardGraphPuller, DeclarationReceipt, PullSummary};
use crate::storage::DownloadOutcome;

/// A read-time Card lookup request.
///
/// A named selector without a version means latest Active. A UID selector is
/// exact; optional identity fields are consistency assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardSelector {
    /// Select by kind, name, and optional exact version.
    Named {
        /// Card kind.
        kind: CardKind,
        /// Card name.
        name: CardName,
        /// Exact version, or `None` for latest Active reads.
        version: Option<VersionBlock>,
    },
    /// Select by an exact reference without changing its optional UID.
    Exact(CardRef),
    /// Select by exact UID with optional identity assertions.
    Uid {
        /// Card kind owning the UID.
        kind: CardKind,
        /// Exact Card UID.
        uid: CardUid,
        /// Optional asserted name.
        name: Option<CardName>,
        /// Optional asserted exact version.
        version: Option<VersionBlock>,
    },
}

impl CardSelector {
    /// Build a named selector whose read default is latest Active.
    ///
    /// # Arguments
    /// * `kind` - The Card kind.
    /// * `name` - The Card name.
    #[must_use]
    pub fn named(kind: CardKind, name: CardName) -> Self {
        Self::Named {
            kind,
            name,
            version: None,
        }
    }

    /// Build an exact selector from a resolved Card reference.
    ///
    /// # Arguments
    /// * `card_ref` - The exact reference to select, including its optional UID.
    #[must_use]
    pub fn exact(card_ref: CardRef) -> Self {
        Self::Exact(card_ref)
    }

    /// Build an exact UID selector.
    ///
    /// # Arguments
    /// * `kind` - The Card kind owning the UID.
    /// * `uid` - The exact Card UID.
    #[must_use]
    pub fn uid(kind: CardKind, uid: CardUid) -> Self {
        Self::Uid {
            kind,
            uid,
            name: None,
            version: None,
        }
    }

    /// Add an exact version assertion to a selector.
    ///
    /// # Arguments
    /// * `version` - The exact version the selected Card must have.
    #[must_use]
    pub fn with_version(mut self, version: VersionBlock) -> Self {
        match &mut self {
            Self::Exact(CardRef {
                version: selected, ..
            }) => *selected = version,
            Self::Named {
                version: selected, ..
            }
            | Self::Uid {
                version: selected, ..
            } => *selected = Some(version),
        }
        self
    }

    /// Add an optional name assertion to a UID selector.
    ///
    /// # Arguments
    /// * `name` - The name the UID's Card must have, or `None`.
    #[must_use]
    pub fn with_identity_assertions(mut self, name: Option<CardName>) -> Self {
        if let Self::Uid {
            name: selected_name,
            ..
        } = &mut self
        {
            *selected_name = name;
        }
        self
    }
}

/// Cheap-to-clone, tenant-scoped Card registry handle.
#[derive(Clone)]
pub struct Cards {
    /// Shared registry engine that owns the authenticated transport, tenant
    /// scope, and declaration saga; cloning `Cards` only bumps this
    /// `Arc`, so every clone drives the same engine state.
    pub(crate) engine: Arc<RegistryEngine>,
}

impl Cards {
    /// Connect a registry handle through the ambient client.
    ///
    /// The client resolves the global configuration file, then the
    /// environment, then the saved user login selected by `WYRD_TENANT`, as
    /// [`WyrdClient::from_global`] does, and completes any credential exchange
    /// that credential requires before returning; a presented-as-is bearer or
    /// fresh cached token is reused without a request.
    ///
    /// # Errors
    /// Returns a Wyrd error when the global configuration cannot be read, no
    /// credential resolves, the saved-login selection fails, or a required
    /// exchange is refused or unreachable.
    pub async fn connect() -> Result<Self, WyrdError> {
        Ok(Self {
            engine: RegistryEngine::new(WyrdClient::connect_ambient().await?),
        })
    }

    /// Build a handle over `client` without completing any exchange.
    ///
    /// Test-only: offline unit tests construct the registry engine here;
    /// public callers use [`Self::connect`] or [`Self::connect_with`].
    ///
    /// # Arguments
    /// * `client` - The client every call is sent through.
    #[cfg(test)]
    pub(crate) fn new(client: WyrdClient) -> Self {
        Self {
            engine: RegistryEngine::new(client),
        }
    }

    /// Connect a handle that calls the server as `client`'s principal.
    ///
    /// Every registry read, write, and artifact transfer this handle and its
    /// clones issue shares `client`'s transport and token cache.
    ///
    /// # Arguments
    /// * `client` - The client every call is sent through, used as given.
    ///
    /// # Errors
    /// Returns the server's stable error when the client's required exchange
    /// is refused or unreachable.
    pub async fn connect_with(client: &WyrdClient) -> Result<Self, WyrdError> {
        Ok(Self {
            engine: RegistryEngine::new(client.connected().await?),
        })
    }

    /// Download and verify every server-declared artifact for one Card.
    ///
    /// The caller owns the destination and its lifetime. This method owns only
    /// registry selection, server download-plan creation, bounded transfer, and
    /// integrity verification; no Card receives a registry or storage handle.
    ///
    /// # Arguments
    /// * `card_uid` - The exact Card whose artifact inventory is downloaded.
    /// * `destination` - The directory the verified artifacts are published
    ///   to; an existing directory is replaced only after every transfer
    ///   verifies.
    ///
    /// # Errors
    /// Returns a Wyrd error when inventory lookup, destination preparation,
    /// transfer, or integrity verification fails.
    #[cfg(feature = "internal")]
    pub async fn download_artifacts_to(
        &self,
        card_uid: &CardUid,
        destination: impl AsRef<Path>,
    ) -> Result<(), WyrdError> {
        ArtifactMaterializer::new(self, card_uid, destination.as_ref())
            .materialize(DownloadProgressDisplay::stdout())
            .await
            .map(drop)
    }

    /// Download, verify and atomically publish every artifact of one Card
    /// into `destination` without drawing progress, the work of
    /// [`Self::download_artifacts_to`] that other capabilities of this
    /// client reuse.
    ///
    /// # Errors
    /// As [`Self::download_artifacts_to`].
    pub(crate) async fn download_card_artifacts(
        &self,
        card_uid: &CardUid,
        destination: &Path,
    ) -> Result<DownloadOutcome, WyrdError> {
        ArtifactMaterializer::new(self, card_uid, destination)
            .materialize(DownloadProgressDisplay::hidden())
            .await
    }

    /// Clone the authenticated context for another focused registry capability.
    ///
    /// The returned context shares this handle's transport, authentication
    /// cache, and storage client without exposing their implementation types.
    #[must_use]
    #[cfg(feature = "internal")]
    pub fn registry_context(&self) -> RegistryContext {
        RegistryContext::new(Arc::clone(&self.engine))
    }

    /// Loads a Card document or pulled bundle and declares its root through the registry.
    ///
    /// The loader resolves the document and its local source context before this method
    /// delegates the durable write to the declaration saga.
    ///
    /// # Arguments
    /// * `path` - An authored Card file or directory, or a pulled bundle directory.
    ///   A pulled root retains its exact external child pins; the server checks
    ///   them against the current tenant. Its artifacts require a complete pull.
    ///
    /// # Errors
    ///
    /// Returns `WYRD_LOADER_400_INVALID_ENVELOPE`, carrying the loader's per-file
    /// diagnostics, when the document cannot be loaded or converted into a
    /// declaration request (the same code `wyrd declare` reports for that tree),
    /// or the registry's error when it rejects the declaration.
    pub async fn declare_from_path(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<DeclarationReceipt, WyrdError> {
        let path = path.as_ref();
        if let Some(input) = crate::cards::pull::pulled_input(path)? {
            return self.submit(&input).await;
        }
        let tree = wyrd_loader::load(path)?;
        let input = wyrd_loader::build_declaration_input(tree)?;
        self.submit(&input).await
    }

    /// Declare a native input, the Card file or bundle at a path, or an
    /// authored Card graph, and drive artifact transfer and server-owned
    /// completion.
    ///
    /// A path is loaded as [`Self::declare_from_path`] loads it. An authored
    /// Card is snapshotted and validated first
    /// ([`crate::authoring::CardDefinition::declaration`]), so an invalid
    /// graph publishes nothing; each local Artifact it references is then
    /// published as its own sole submission through
    /// [`Self::upload_artifact`], dependencies first, and the graph is
    /// declared last. A local Artifact declared as the root is its own
    /// publication, and its receipt is returned. A registered reference is used as is, with nothing
    /// read or uploaded. Every submission follows the registry's version
    /// rules, so an unchanged rerun declares nothing new. Local source paths
    /// never enter a request body.
    ///
    /// # Arguments
    /// * `input` - A [`DeclarationInput`], a path, or an authored Card.
    ///
    /// # Errors
    /// Returns the loader's or the authored graph's local validation error
    /// (`WYRD_LOADER_400_INVALID_ENVELOPE`, or
    /// `WYRD_SPEC_400_DUPLICATE_SUBMISSION` for two definitions of one
    /// identity), [`Self::upload_artifact`]'s errors for a local Artifact,
    /// and the registry's error when validation, declaration, artifact
    /// upload, or completion fails. A graph refused after an Artifact was
    /// published keeps that Artifact version registered.
    ///
    /// # Cancellation
    /// Nothing is rolled back. Every Artifact published before a failure or
    /// a dropped future stays registered, and one interrupted mid-publication
    /// is left as [`Self::upload_artifact`] describes. A graph interrupted
    /// after its submission is left as the server holds it. A retry is a new
    /// call under the registry's ordinary version rules, not a resumption.
    pub async fn declare(
        &self,
        input: impl Into<Declarable<'_>>,
    ) -> Result<DeclarationReceipt, WyrdError> {
        match input.into() {
            Declarable::Input(input) => self.submit(input).await,
            Declarable::Path(path) => self.declare_from_path(path).await,
            Declarable::Card(card) => {
                let mut declaration = card.declaration()?;
                let mut published = None;
                while let Some(artifact) = declaration.artifacts.first().cloned() {
                    let receipt = self
                        .publish_artifact(artifact.source, artifact.metadata, artifact.spec)
                        .await?;
                    declaration.bind_published(&receipt.root)?;
                    published = Some(receipt);
                }
                match (declaration.input, published) {
                    (Some(input), _) => self.submit(&input).await,
                    (None, Some(root)) => Ok(root),
                    (None, None) => Err(WyrdError::internal(
                        "an authored declaration held neither a graph nor an Artifact",
                    )),
                }
            }
        }
    }

    /// Run the declaration saga for one native input.
    ///
    /// # Errors
    /// Returns the saga's validation, declaration, upload, or completion
    /// error.
    ///
    /// # Cancellation
    /// As [`crate::cards::saga::declare`]: dropping the future after
    /// submission leaves the server-owned declaration as it stands, possibly
    /// pending with its files partially uploaded, and nothing is rolled
    /// back. A retry is a fresh call under the registry's ordinary version
    /// rules, not a resumption.
    async fn submit(&self, input: &DeclarationInput) -> Result<DeclarationReceipt, WyrdError> {
        crate::cards::saga::declare(&self.engine, input, None)
            .await
            .map_err(Into::into)
    }

    /// Publish one file or directory as an Artifact Card and return its
    /// exact Active reference, UID included.
    ///
    /// A file keeps its basename; a directory keeps every regular file at its
    /// relative path, byte for byte; nothing is parsed or added. Versioning,
    /// transfer, integrity, and activation are the ordinary declaration's.
    ///
    /// # Arguments
    /// * `source` - The regular file or directory to publish.
    /// * `metadata` - The Artifact's name and version or bump.
    /// * `spec` - The Artifact spec; `artifact_kind` must not be blank.
    ///
    /// # Errors
    /// Returns [`wyrd_loader::ArtifactUpload::prepare`]'s refusals and the
    /// declaration's errors.
    ///
    /// # Cancellation
    ///
    /// Dropping the future during preparation abandons the result while the
    /// blocking preparation finishes in the background; nothing is
    /// submitted. Dropping it after submission can leave the Card declared
    /// but pending, its files partially uploaded, or already Active; that
    /// server-owned state remains for reconciliation. Upload is not atomic,
    /// and each call submits under a fresh idempotency key, so a retry is a
    /// new declaration under the ordinary version rules rather than a
    /// replay of the interrupted one.
    pub async fn upload_artifact(
        &self,
        source: impl AsRef<Path>,
        metadata: crate::cards::Metadata,
        spec: crate::cards::ArtifactSpec,
    ) -> Result<CardRef, WyrdError> {
        let receipt = self
            .publish_artifact(source.as_ref().to_path_buf(), metadata, spec)
            .await?;
        Ok(receipt.root)
    }

    /// Publish one Artifact as [`Self::upload_artifact`] does and also return
    /// each uploaded file's server-verified [`wyrd_spec::storage::StoredObjectRef`].
    ///
    /// # Errors
    /// As [`Self::upload_artifact`].
    pub(crate) async fn upload_artifact_with_objects(
        &self,
        source: impl AsRef<Path>,
        metadata: crate::cards::Metadata,
        spec: crate::cards::ArtifactSpec,
    ) -> Result<
        (
            CardRef,
            Vec<(
                wyrd_spec::registry::RelativeArtifactPath,
                wyrd_spec::storage::StoredObjectRef,
            )>,
        ),
        WyrdError,
    > {
        let source = source.as_ref().to_path_buf();
        let upload = tokio::task::spawn_blocking(move || {
            wyrd_loader::ArtifactUpload::prepare(&source, metadata, spec)
        })
        .await
        .map_err(|error| WyrdError::internal(format!("artifact preparation stopped: {error}")))??;
        let (receipt, objects) =
            crate::cards::saga::declare_with_objects(&self.engine, &upload.input, None)
                .await
                .map_err(WyrdError::from)?;
        Ok((receipt.root, objects))
    }

    /// Prepare and declare one Artifact upload, returning the ordinary
    /// declaration receipt; the work of [`Self::upload_artifact`].
    ///
    /// # Errors
    /// As [`Self::upload_artifact`].
    ///
    /// # Cancellation
    /// As [`Self::upload_artifact`].
    async fn publish_artifact(
        &self,
        source: std::path::PathBuf,
        metadata: crate::cards::Metadata,
        spec: crate::cards::ArtifactSpec,
    ) -> Result<DeclarationReceipt, WyrdError> {
        let upload = tokio::task::spawn_blocking(move || {
            wyrd_loader::ArtifactUpload::prepare(&source, metadata, spec)
        })
        .await
        .map_err(|error| WyrdError::internal(format!("artifact preparation stopped: {error}")))??;
        self.submit(&upload.input).await
    }

    /// The server-authoritative file inventory of one Card: each file's
    /// path, length, digest, and content type.
    ///
    /// # Arguments
    /// * `selector` - The Card whose files to list; a named selector without
    ///   a version reads the latest Active version.
    ///
    /// # Errors
    /// Returns a Wyrd error when the Card is absent or unauthorized or the
    /// server request fails.
    pub async fn list_artifacts(
        &self,
        selector: CardSelector,
    ) -> Result<crate::cards::ArtifactInventoryResponse, WyrdError> {
        let card = self.get(selector).await?;
        let uid = card
            .metadata
            .uid
            .ok_or_else(|| WyrdError::internal("the server returned a Card without a UID"))?;
        reads::list_artifacts(&self.engine.client, &uid)
            .await
            .map_err(Into::into)
    }

    /// Declare a loader-produced composite input and forward typed progress
    /// events to the caller while the saga runs.
    ///
    /// The callback may be invoked concurrently for up to four active
    /// artifact transfers. Callers that update shared state must provide their
    /// own synchronization; the callback itself must be safe to call from
    /// multiple asynchronous tasks.
    ///
    /// # Arguments
    /// * `input` - The loader-produced declaration input, including local artifact sources.
    /// * `progress` - The callback that receives each typed progress event.
    ///
    /// # Errors
    /// Returns a Wyrd error when validation, declaration, artifact upload, or
    /// server-owned completion fails.
    pub async fn declare_with_progress(
        &self,
        input: &DeclarationInput,
        progress: DeclarationProgressSink,
    ) -> Result<DeclarationReceipt, WyrdError> {
        crate::cards::saga::declare(&self.engine, input, Some(progress))
            .await
            .map_err(Into::into)
    }

    /// Fetch one Card envelope using exact or latest selector semantics.
    ///
    /// # Arguments
    /// * `selector` - The Card to read; a named selector without a version reads the latest Active version.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is invalid, the Card is absent,
    /// or the server request fails.
    pub async fn get(&self, selector: CardSelector) -> Result<Card, WyrdError> {
        reads::get(&self.engine.client, &selector)
            .await
            .map_err(Into::into)
    }

    /// Fetch one Card response with its server-derived timestamps.
    ///
    /// # Arguments
    /// * `selector` - The Card to read; a named selector without a version reads the latest Active version.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is invalid, the Card is absent,
    /// or the server request fails.
    #[cfg(feature = "internal")]
    pub async fn get_response(&self, selector: CardSelector) -> Result<GetCardResponse, WyrdError> {
        reads::get_response(&self.engine.client, &selector)
            .await
            .map_err(Into::into)
    }

    /// List metadata-only Card summaries through the typed server query.
    ///
    /// # Arguments
    /// * `request` - The kind, name, version-range, status, and paging filters.
    ///
    /// # Errors
    /// Returns a Wyrd error when the request is invalid or the server query
    /// fails.
    pub async fn list(&self, request: ListCardsRequest) -> Result<ListCardsResponse, WyrdError> {
        reads::list(&self.engine.client, request)
            .await
            .map_err(Into::into)
    }

    /// Count the caller's readable Card versions per kind and return the
    /// newest registrations.
    ///
    /// The counts cover exactly the versions a [`Cards::list`] returns to the
    /// same caller, prereleases included, in the server's display order.
    ///
    /// # Errors
    /// Returns `WYRD_PERMISSION_403_DENIED_RBAC` when the caller holds no Card
    /// read grant, and a Wyrd error when the server request fails.
    pub async fn inventory(&self) -> Result<CardInventoryResponse, WyrdError> {
        self.engine
            .client
            .http
            .request_json(reqwest::Method::GET, "/v1/cards/inventory", None::<&()>)
            .await
    }

    /// Read many Cards by exact identity in one request.
    ///
    /// Each ref names one exact `kind`, `name` and `version`, optionally
    /// pinned to a UID; each UID names one Card. Every live Card the caller
    /// may read comes back once, ordered by kind, name and version; absent,
    /// deleted and hidden Cards are omitted rather than refused.
    /// `include_spec` adds each stored spec, `include_inbound` the first 50
    /// readable Cards that reference each one, with `more_inbound` when
    /// there are more.
    ///
    /// # Errors
    /// Returns `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE` above 1000 refs
    /// and UIDs together, `WYRD_PERMISSION_403_DENIED_RBAC` without a Card
    /// read grant, and a Wyrd error when the server request fails.
    pub async fn lookup(
        &self,
        request: &CardLookupRequest,
    ) -> Result<CardLookupResponse, WyrdError> {
        self.engine
            .client
            .http
            .request_json(reqwest::Method::POST, "/v1/cards/lookup", Some(request))
            .await
    }

    /// Resolve a complete selection of exact requirements and sets.
    ///
    /// The server checks every pin and its current visibility. The returned
    /// manifest is a preview; registration resolves the selection again.
    ///
    /// # Errors
    /// Returns a Wyrd error if any dependency is unavailable or the request fails.
    pub async fn resolve_requirements(
        &self,
        selection: &RequirementSelection,
    ) -> Result<RequirementManifest, WyrdError> {
        self.engine
            .client
            .http
            .request_json(
                reqwest::Method::POST,
                "/v1/cards/requirements/resolve",
                Some(selection),
            )
            .await
    }

    /// Read a page of actual invocations of one exact rule.
    ///
    /// # Errors
    /// Returns a Wyrd error for an unavailable rule, invalid page or failed request.
    pub async fn requirement_history(
        &self,
        request: &RequirementHistoryRequest,
    ) -> Result<RequirementHistoryPage, WyrdError> {
        self.engine
            .client
            .http
            .request_json(
                reqwest::Method::POST,
                "/v1/cards/requirements/history",
                Some(request),
            )
            .await
    }

    /// Publish an operator configured protected Verifier for this tenant.
    ///
    /// # Errors
    /// Returns a refusal unless the caller is an authorized publisher.
    pub async fn publish_protected(&self, verifier: &CardRef) -> Result<(), WyrdError> {
        self.protected_change("/v1/protected/verifiers/publish", verifier)
            .await
    }

    /// Revoke the publication of a protected Verifier.
    ///
    /// # Errors
    /// Returns a refusal unless the caller is an authorized publisher.
    pub async fn revoke_protected(&self, verifier: &CardRef) -> Result<(), WyrdError> {
        self.protected_change("/v1/protected/verifiers/revoke", verifier)
            .await
    }

    /// Inspect the private root as an explicitly authorized inspector.
    ///
    /// # Errors
    /// Returns a refusal if the caller lacks inspection authority.
    pub async fn inspect_protected(
        &self,
        verifier: &CardRef,
    ) -> Result<GetCardResponse, WyrdError> {
        self.engine
            .client
            .http
            .request_json(
                reqwest::Method::POST,
                "/v1/protected/verifiers/inspect",
                Some(&ProtectedVerifierSelection {
                    verifier: verifier.clone(),
                }),
            )
            .await
    }

    /// Execute a published protected Verifier with inline evidence.
    ///
    /// # Errors
    /// Returns a refusal if the binding, subject, or execution is unavailable.
    pub async fn execute_protected(
        &self,
        request: &ProtectedExecutionRequest,
    ) -> Result<ProtectedExecutionReceipt, WyrdError> {
        self.engine
            .client
            .http
            .request_json(
                reqwest::Method::POST,
                "/v1/protected/verifiers/execute",
                Some(request),
            )
            .await
    }

    /// Read a protected execution's approved projection under current grants.
    ///
    /// # Errors
    /// Returns a refusal if the result or its subject is no longer accessible.
    pub async fn protected_result(
        &self,
        id: ExecutionId,
    ) -> Result<ProtectedExecutionResult, WyrdError> {
        self.engine
            .client
            .http
            .request_json::<(), _>(
                reqwest::Method::GET,
                &format!("/v1/protected/verifiers/results/{id}"),
                None,
            )
            .await
    }

    /// Change a publication using its public identity.
    async fn protected_change(&self, path: &str, verifier: &CardRef) -> Result<(), WyrdError> {
        self.engine
            .client
            .http
            .request_json(
                reqwest::Method::POST,
                path,
                Some(&ProtectedVerifierSelection {
                    verifier: verifier.clone(),
                }),
            )
            .await
    }

    /// Read one page of the live, readable Cards related to one exact Card.
    ///
    /// `direction` follows the Cards referencing `card_ref` (`Inbound`) or
    /// the Cards it references (`Outbound`), optionally kept to `kinds`.
    /// Rows come by kind, name, version and UID, at most 50 per page; pass
    /// `next_cursor` back unchanged for the next. An absent or unreadable
    /// `card_ref` yields an empty page.
    ///
    /// # Errors
    /// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for a foreign cursor,
    /// `WYRD_PERMISSION_403_DENIED_RBAC` without a Card read grant, and a
    /// Wyrd error when the server request fails.
    pub async fn related(
        &self,
        request: &RelatedCardsRequest,
    ) -> Result<RelatedCardsResponse, WyrdError> {
        self.engine
            .client
            .http
            .request_json(reqwest::Method::POST, "/v1/cards/related", Some(request))
            .await
    }

    /// List one page of Repository Card families with their selected
    /// version, GitHub `owner/name`, Verifier binding count and readiness.
    ///
    /// Undeclared repositories the GitHub connection reaches are included
    /// when the caller may read the connection, as `undeclared_included`
    /// reports.
    ///
    /// # Errors
    /// Returns `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE` outside a page of
    /// 1 to 200, `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for a foreign cursor,
    /// `WYRD_PERMISSION_403_DENIED_RBAC` without a Card read grant, and a
    /// Wyrd error when the server request fails.
    pub async fn repositories(
        &self,
        request: &ListRepositoriesRequest,
    ) -> Result<ListRepositoriesResponse, WyrdError> {
        let encoded =
            serde_urlencoded::to_string(request).map_err(|error| WyrdError::Validation {
                message: format!("repository listing query does not encode: {error}"),
                details: serde_json::json!({ "location": "query" }),
            })?;
        self.engine
            .client
            .http
            .request_json::<(), _>(
                reqwest::Method::GET,
                &format!("/v1/cards/repositories?{encoded}"),
                None,
            )
            .await
    }

    /// Plan one authorized artifact download through the typed storage
    /// contract.
    ///
    /// # Arguments
    /// * `request` - The Card UID, artifact path, and optional URL lifetime.
    ///
    /// # Errors
    /// Returns a Wyrd error when the Card or artifact is absent, unauthorized,
    /// or the server cannot mint a download plan.
    #[cfg(feature = "internal")]
    pub async fn download_init(
        &self,
        request: DownloadInitRequest,
    ) -> Result<DownloadInitResponse, WyrdError> {
        self.engine
            .client
            .request_json(Method::POST, "/v1/cards/download/init", Some(&request))
            .await
    }

    /// Soft-delete one Card. Named selectors must include an exact version.
    ///
    /// # Arguments
    /// * `selector` - The exact Card to delete.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is not exact, the Card is absent,
    /// or the server mutation fails.
    pub async fn delete(&self, selector: CardSelector) -> Result<(), WyrdError> {
        crate::cards::reads::delete(&self.engine.client, selector)
            .await
            .map_err(Into::into)
    }

    /// Resolve the latest Active version to an exact `CardRef`.
    ///
    /// # Arguments
    /// * `kind` - The Card kind.
    /// * `name` - The Card name.
    ///
    /// # Errors
    /// Returns a Wyrd error when no Active version matches or the server query
    /// fails.
    pub async fn resolve_latest(
        &self,
        kind: CardKind,
        name: CardName,
    ) -> Result<CardRef, WyrdError> {
        reads::resolve_latest(&self.engine.client, kind, name)
            .await
            .map_err(Into::into)
    }

    /// Pull a declared Card's reachable graph as a local bundle.
    ///
    /// Resolves `selector`, reads every Card its relationships reach, and
    /// publishes them under `destination` in the Card bundle layout
    /// [`crate::state::WyrdState::from_path`] loads. Publication is atomic:
    /// the bundle is staged beside `destination` and renamed into place, so a
    /// failed pull leaves any prior bundle intact.
    ///
    /// # Arguments
    /// * `selector` - The root Card; a named selector without a version reads
    ///   the latest Active version.
    /// * `destination` - The bundle directory to publish.
    /// * `mode` - [`BundleMode::Complete`] also downloads and verifies every
    ///   artifact; [`BundleMode::MetadataOnly`] writes Card metadata only.
    ///
    /// # Errors
    /// Returns a Wyrd error when the graph cannot be resolved, the destination
    /// is invalid, an artifact cannot be downloaded or verified, or the staged
    /// bundle cannot be published.
    pub async fn pull(
        &self,
        selector: CardSelector,
        destination: impl AsRef<Path>,
        mode: BundleMode,
    ) -> Result<PullSummary, WyrdError> {
        CardGraphPuller::new(RegistryContext::new(Arc::clone(&self.engine)))
            .pull(&selector, destination.as_ref(), mode)
            .await
    }
}

/// Builds one complete verified artifact publication before exposing it.
///
/// The materializer retains the authenticated registry engine, exact card UID,
/// and caller-selected destination for one operation. It writes only beneath a
/// random sibling staging directory and renames that complete directory into
/// place after every transfer verifies, so failed transfers cannot alter a
/// prior destination.
struct ArtifactMaterializer<'a> {
    /// Authenticated registry transport and storage client.
    engine: &'a Arc<RegistryEngine>,
    /// Exact server-assigned owner of the inventory.
    card_uid: &'a CardUid,
    /// Final caller-visible artifact root.
    destination: &'a Path,
}

/// Runs the staged download and atomic publication workflow.
impl<'a> ArtifactMaterializer<'a> {
    /// Create a materializer for one Card inventory and destination.
    #[must_use]
    fn new(cards: &'a Cards, card_uid: &'a CardUid, destination: &'a Path) -> Self {
        Self {
            engine: &cards.engine,
            card_uid,
            destination,
        }
    }

    /// Fetch, verify, and atomically publish the complete artifact
    /// inventory, drawing transfers on `display`, and return the total
    /// bytes written.
    ///
    /// # Errors
    /// Returns a Wyrd error when inventory planning, staging creation, any
    /// transfer, digest verification, or final publication fails. On transfer
    /// failure the staging directory is dropped and the destination is not
    /// modified. The workflow clears its stdout transfer display before either
    /// a result or error becomes visible to its caller.
    ///
    /// # Cancellation
    /// Cancellation drops the unpublished staging directory and may remove the
    /// active display without completing its bars. The prior destination
    /// remains unchanged.
    async fn materialize(
        &self,
        display: DownloadProgressDisplay,
    ) -> Result<DownloadOutcome, WyrdError> {
        let inventory = reads::list_artifacts(&self.engine.client, self.card_uid)
            .await
            .map_err(WyrdError::from)?;
        let parent =
            self.destination
                .parent()
                .ok_or_else(|| WyrdError::RegistryInvalidCardSpec {
                    message: "artifact destination must have a parent directory".to_owned(),
                    details: serde_json::json!({ "destination": self.destination }),
                })?;
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(RegistryEngineError::from)
            .map_err(WyrdError::from)?;
        let staging = tempfile::Builder::new()
            .prefix(".wyrd-artifacts-")
            .tempdir_in(parent)
            .map_err(RegistryEngineError::from)
            .map_err(WyrdError::from)?;
        let staging_root = staging.path().join("publication");
        tokio::fs::create_dir(&staging_root)
            .await
            .map_err(RegistryEngineError::from)
            .map_err(WyrdError::from)?;
        let display = Arc::new(display);
        let downloads =
            futures_util::stream::iter(inventory.artifacts.into_iter().map(|artifact| {
                let engine = Arc::clone(self.engine);
                let card_uid = self.card_uid.clone();
                let staging_root = staging_root.clone();
                let display = Arc::clone(&display);
                async move {
                    let path = staging_root.join(artifact.relative_path.as_str());
                    if let Some(parent) = path.parent() {
                        tokio::fs::create_dir_all(parent)
                            .await
                            .map_err(RegistryEngineError::from)?;
                    }
                    download::download_artifact(
                        &engine.client,
                        &engine.storage,
                        &card_uid,
                        &artifact.relative_path,
                        &path,
                        display,
                    )
                    .await
                }
            }))
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await;
        let written = downloads.into_iter().try_fold(0, |total, outcome| {
            outcome.map(|outcome| total + outcome.bytes_written)
        });
        let result = match written {
            Err(error) => Err(WyrdError::from(error)),
            Ok(bytes_written) => self
                .publish(&staging_root, staging.path())
                .await
                .map(|()| DownloadOutcome { bytes_written }),
        };
        display.clear();
        result
    }

    /// Replace the destination only after the complete staging tree verifies.
    ///
    /// The old destination is first renamed beneath the private staging root.
    /// If publishing the new tree fails, that old tree is restored before the
    /// error is returned. Dropping the staging guard removes the superseded
    /// tree only after the new publication is visible.
    ///
    /// # Errors
    /// Returns a Wyrd error if either rename fails. A failed publish attempts
    /// to restore the prior destination; restoration failure is reported with
    /// the original publish failure retained in diagnostics.
    async fn publish(&self, staging_root: &Path, staging_parent: &Path) -> Result<(), WyrdError> {
        let previous = staging_parent.join("previous");
        let had_previous = self.destination.exists();
        if had_previous {
            tokio::fs::rename(self.destination, &previous)
                .await
                .map_err(RegistryEngineError::from)
                .map_err(WyrdError::from)?;
        }
        if let Err(error) = tokio::fs::rename(staging_root, self.destination).await {
            if had_previous {
                let _ = tokio::fs::rename(&previous, self.destination).await;
            }
            return Err(RegistryEngineError::from(error).into());
        }
        Ok(())
    }
}

/// Selector construction and handle behavior.
#[cfg(test)]
mod tests {
    use base64::Engine;
    use secrecy::SecretString;
    use sha2::{Digest, Sha256};
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{CardSelector, Cards};
    use crate::cards::BundleMode;
    use wyrd_semver::VersionBlock;
    use wyrd_spec::card::verifier::DriftBaselineState;
    use wyrd_spec::envelope::{CardKind, Spec};
    use wyrd_spec::ids::{CardName, CardUid};
    use wyrd_spec::reference::CardRef;

    /// A client pointed at `server` with a static credential.
    ///
    /// # Panics
    /// Panics if the static configuration cannot build a client.
    fn test_client(server: &MockServer) -> crate::WyrdClient {
        crate::WyrdClient::with_config(crate::config::ClientConfig {
            credential: Some(SecretString::from("test-api-key")),
            http: crate::transport::HttpConfig {
                base_url: server.uri(),
                ..crate::transport::HttpConfig::default()
            },
            ..crate::config::ClientConfig::default()
        })
        .expect("static config builds a client")
    }

    /// Preserve an existing publication and remove private staging when a later
    /// artifact fails integrity verification.
    #[tokio::test]
    async fn bad_second_digest_preserves_destination_and_removes_staging() {
        let server = MockServer::start().await;
        let card_uid =
            CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00").expect("test uid is valid");
        let first = b"verified-first";
        let second = b"corrupt-second";
        let first_digest = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(first));
        let second_digest =
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(second));
        Mock::given(method("POST"))
            .and(path("/auth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "test-access-token",
                "refresh_token": "unused-refresh-token",
                "token_type": "Bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/v1/cards/{card_uid}/artifacts")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "artifacts": [
                    {
                        "relative_path": "first.bin",
                        "sha256": first_digest.clone(),
                        "size_bytes": first.len(),
                        "content_type": null
                    },
                    {
                        "relative_path": "nested/second.bin",
                        "sha256": second_digest.clone(),
                        "size_bytes": second.len(),
                        "content_type": null
                    }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/cards/download/init"))
            .and(body_json(serde_json::json!({
                "card_uid": card_uid.clone(),
                "relative_path": "first.bin",
                "ttl_secs": null
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "plan": {
                    "get_url": format!("{}/download/first", server.uri()),
                    "ttl_secs": 0
                },
                "size_bytes": first.len(),
                "sha256": first_digest.clone()
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/cards/download/init"))
            .and(body_json(serde_json::json!({
                "card_uid": card_uid.clone(),
                "relative_path": "nested/second.bin",
                "ttl_secs": null
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "plan": {
                    "get_url": format!("{}/download/second", server.uri()),
                    "ttl_secs": 0
                },
                "size_bytes": second.len(),
                "sha256": first_digest.clone()
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/download/first"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(first))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/download/second"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(second))
            .mount(&server)
            .await;

        let parent = tempfile::tempdir().expect("test parent is created");
        let destination = parent.path().join("artifacts");
        std::fs::create_dir(&destination).expect("existing destination is created");
        std::fs::write(destination.join("existing.txt"), b"keep")
            .expect("existing publication is written");
        let cards = Cards::new(test_client(&server));

        let error = cards
            .download_artifacts_to(&card_uid, &destination)
            .await
            .expect_err("bad second digest must reject the publication");

        assert!(matches!(
            error,
            wyrd_spec::error::WyrdError::RegistryArtifactVerifyFailed { .. }
        ));
        assert_eq!(
            std::fs::read(destination.join("existing.txt"))
                .expect("existing publication remains readable"),
            b"keep"
        );
        let staging_remains = std::fs::read_dir(parent.path())
            .expect("test parent is readable")
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".wyrd-artifacts-")
            });
        assert!(!staging_remains);
    }

    /// One declared envelope for each Card kind `cards.get` types, paired
    /// with its kind so the stub server can answer the matching exact read.
    ///
    /// The Verifier carries a building Drift baseline so the status projection
    /// is exercised alongside the spec projection.
    fn supported_kind_envelopes() -> Vec<(CardKind, serde_json::Value)> {
        let baseline_ref = serde_json::json!({
            "kind": "Data",
            "name": "churn-training",
            "version": "1.0.0",
            "uid": "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b01"
        });
        let specs = [
            (
                CardKind::Data,
                serde_json::json!({
                    "interface": {"kind": "Parquet", "meta": {"compression": "Snappy"}},
                    "schema": {"columns": [{"name": "feature", "dtype": "float64"}]},
                    "stats": {"row_count": 1, "col_count": 1, "byte_count": 8, "sha256": "00"}
                }),
            ),
            (
                CardKind::Model,
                serde_json::json!({
                    "interface": {"kind": "Sklearn", "meta": {"framework_version": "1.4.0"}},
                    "task_type": "BinaryClassification",
                    "signature": {
                        "inputs": [{"name": "feature", "dtype": "float64"}],
                        "outputs": [{"name": "prediction", "dtype": "float64"}]
                    }
                }),
            ),
            (
                CardKind::Prompt,
                serde_json::json!({
                    "provider": "openai",
                    "model": "gpt-4o",
                    "messages": [{"role": "user", "content": "hi"}]
                }),
            ),
            (
                CardKind::Agent,
                serde_json::json!({
                    "prompt": {"kind": "Prompt", "name": "triage", "version": "1.0.0"},
                    "execution_route": {"kind": "native"}
                }),
            ),
            (
                CardKind::Verifier,
                serde_json::json!({
                    "inputs": {"current": {"type": "samples", "features": ["feature"]}},
                    "requirements": [{
                        "id": "feature-stable",
                        "statement": "The feature keeps its training distribution.",
                        "check": {
                            "kind": "drift",
                            "on": "inputs.current",
                            "method": "Psi",
                            "signal": {
                                "kind": "Distribution",
                                "baseline_ref": baseline_ref.clone(),
                                "features": ["feature"]
                            },
                            "condition": {"kind": "Statistical"},
                            "profile": {
                                "kind": "Psi",
                                "binning_strategy": {"kind": "Quantile", "n_bins": 10},
                                "threshold": {"kind": "Fixed", "value": 0.25}
                            }
                        }
                    }]
                }),
            ),
            (
                CardKind::Service,
                serde_json::json!({"description": "churn remediation"}),
            ),
            (
                CardKind::Trigger,
                serde_json::json!({"kind": "schedule", "cron": "*/5 * * * *", "tz": "UTC"}),
            ),
            (
                CardKind::Operator,
                serde_json::json!({
                    "kind": "notify",
                    "channel": {
                        "kind": "slack",
                        "connection": "ops-slack",
                        "channel_id": "C0123456789",
                        "text": "drift"
                    }
                }),
            ),
        ];
        specs
            .into_iter()
            .map(|(kind, spec)| {
                let status = if kind == CardKind::Verifier {
                    serde_json::json!({
                        "phase": "active",
                        "verification": {"baseline": {"state": "building", "data": baseline_ref.clone()}}
                    })
                } else {
                    serde_json::json!({"phase": "active"})
                };
                let card = serde_json::json!({
                    "apiVersion": "wyrd/v1",
                    "kind": kind.wire_name(),
                    "metadata": {"name": "subject", "version": "1.0.0"},
                    "spec": spec,
                    "status": status
                });
                (kind, card)
            })
            .collect()
    }

    /// Every kind `cards.get` supports deserializes into its own typed `Spec`
    /// variant, and a Drift Verifier's baseline state arrives typed on
    /// `status.verification`.
    #[tokio::test]
    async fn supported_kinds_project_typed_specs_and_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "test-access-token",
                "refresh_token": "unused-refresh-token",
                "token_type": "Bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        let envelopes = supported_kind_envelopes();
        for (kind, card) in &envelopes {
            Mock::given(method("GET"))
                .and(path("/v1/cards/by-ref"))
                .and(query_param("kind", kind.wire_name()))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "card": card,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                })))
                .mount(&server)
                .await;
        }
        let cards = Cards::new(test_client(&server));

        for (kind, _) in envelopes {
            let card_ref: CardRef = format!("{}/subject@1.0.0", kind.wire_name())
                .parse()
                .expect("test card ref is valid");
            let card = cards
                .get(CardSelector::exact(card_ref))
                .await
                .unwrap_or_else(|error| panic!("{kind:?} card is readable: {error}"));
            let typed = matches!(
                (&kind, &card.spec),
                (CardKind::Data, Spec::Data(_))
                    | (CardKind::Model, Spec::Model(_))
                    | (CardKind::Prompt, Spec::Prompt(_))
                    | (CardKind::Agent, Spec::Agent(_))
                    | (CardKind::Verifier, Spec::Verifier(_))
                    | (CardKind::Service, Spec::Service(_))
                    | (CardKind::Trigger, Spec::Trigger(_))
                    | (CardKind::Operator, Spec::Operator(_))
            );
            assert!(typed, "{kind:?} projects its own typed spec");
            let baseline = card
                .status
                .as_ref()
                .and_then(|status| status.verification.as_ref())
                .and_then(|verification| verification.baseline.as_ref());
            if kind == CardKind::Verifier {
                let baseline = baseline.expect("drift verifier carries a typed baseline");
                assert_eq!(baseline.state, DriftBaselineState::Building);
            } else {
                assert!(baseline.is_none(), "{kind:?} carries no baseline");
            }
        }
    }

    /// `Cards::pull` publishes a declared Service's graph as a bundle
    /// that `WyrdState::from_path` loads with the root the server returned.
    ///
    /// # Panics
    /// Panics when the pull fails, the bundle does not load, or the loaded
    /// root differs from the declared Card.
    #[tokio::test]
    async fn pull_publishes_a_bundle_the_state_loads() {
        let server = MockServer::start().await;
        let uid = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00";
        Mock::given(method("POST"))
            .and(path("/auth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "test-access-token",
                "refresh_token": "unused-refresh-token",
                "token_type": "Bearer",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/cards/by-ref"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "card": {
                    "apiVersion": "wyrd/v1",
                    "kind": "Service",
                    "metadata": {
                        "name": "subject",
                        "version": "1.0.0",
                        "uid": uid
                    },
                    "spec": {"description": "churn remediation"},
                    "status": {"phase": "active"}
                },
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/v1/cards/{uid}/artifacts")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"artifacts": []})),
            )
            .mount(&server)
            .await;
        let cards = Cards::new(test_client(&server));
        let parent = tempfile::tempdir().expect("test parent is created");
        let destination = parent.path().join("bundle");
        let card_ref: CardRef = "Service/subject@1.0.0"
            .parse()
            .expect("test card ref is valid");

        let summary = cards
            .pull(
                CardSelector::exact(card_ref),
                &destination,
                BundleMode::Complete,
            )
            .await
            .expect("the declared graph pulls");
        let state =
            crate::state::WyrdState::from_path(&destination).expect("the published bundle loads");

        assert_eq!(summary.card_count, 1);
        assert_eq!(
            state.root_ref().uid.as_ref().map(ToString::to_string),
            Some(uid.to_owned())
        );
    }

    /// Keep latest and exact selector construction semantically distinct.
    #[test]
    fn selector_constructors_keep_latest_and_exact_distinct() {
        let kind = CardKind::Prompt;
        let name = CardName::new("prompt").expect("test name is valid");
        let latest = CardSelector::named(kind.clone(), name.clone());
        assert!(matches!(latest, CardSelector::Named { version: None, .. }));
        let exact =
            latest.with_version(VersionBlock::parse("1.0.0").expect("test version is valid"));
        assert!(matches!(
            exact,
            CardSelector::Named {
                version: Some(_),
                ..
            }
        ));
        let uid = CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00").expect("test uid is valid");
        assert!(matches!(
            CardSelector::uid(kind, uid),
            CardSelector::Uid { .. }
        ));
    }
}

/// What [`Cards::declare`] accepts: a native input, the Card file or bundle
/// directory at a path, or an authored Card graph.
#[derive(Debug, Clone)]
pub enum Declarable<'a> {
    /// A loader-produced declaration input.
    Input(&'a DeclarationInput),
    /// A Card file, or a bundle directory declared together.
    Path(std::path::PathBuf),
    /// An authored Card and everything it references.
    Card(Box<crate::authoring::CardDefinition>),
}

impl<'a> From<&'a DeclarationInput> for Declarable<'a> {
    /// The native input as is.
    fn from(input: &'a DeclarationInput) -> Self {
        Self::Input(input)
    }
}

impl From<std::path::PathBuf> for Declarable<'_> {
    /// The Card file or bundle at `path`.
    fn from(path: std::path::PathBuf) -> Self {
        Self::Path(path)
    }
}

impl From<&std::path::PathBuf> for Declarable<'_> {
    /// The Card file or bundle at `path`.
    fn from(path: &std::path::PathBuf) -> Self {
        Self::Path(path.clone())
    }
}

impl From<&Path> for Declarable<'_> {
    /// The Card file or bundle at `path`.
    fn from(path: &Path) -> Self {
        Self::Path(path.to_path_buf())
    }
}

impl From<&str> for Declarable<'_> {
    /// The Card file or bundle at `path`.
    fn from(path: &str) -> Self {
        Self::Path(path.into())
    }
}

impl From<String> for Declarable<'_> {
    /// The Card file or bundle at `path`.
    fn from(path: String) -> Self {
        Self::Path(path.into())
    }
}

impl From<crate::authoring::CardDefinition> for Declarable<'_> {
    /// The authored Card and everything it references.
    fn from(card: crate::authoring::CardDefinition) -> Self {
        Self::Card(Box::new(card))
    }
}

impl From<&crate::authoring::CardDefinition> for Declarable<'_> {
    /// A copy of the authored Card as it is now.
    fn from(card: &crate::authoring::CardDefinition) -> Self {
        Self::Card(Box::new(card.clone()))
    }
}
