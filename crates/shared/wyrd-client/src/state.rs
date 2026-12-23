//! Local loading and indexing of complete hydrated Card bundles.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::WyrdClient;
use crate::bifrost::{Bifrost, BifrostOptions, QueueConfig, TableConfig};
use crate::cards::{CardSelector, Cards, Declarable};
use crate::environment::Environment;
use crate::error::WyrdClientError;
use crate::observe::Run;
use crate::observe::lifecycle::{BifrostLifecycle, StartClaim, StartedBifrost};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wyrd_cards::data::DataCard;
use wyrd_cards::model::ModelCard;
use wyrd_cards::prompt::PromptCard;
use wyrd_spec::api_version::ApiVersion;
use wyrd_spec::card::agent::AgentCard;
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::envelope::{Card, CardKind, Relationships, Spec};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::{
    CardRef, registration_only_sibling_refs, scope_child_card_refs, unresolved_card_ref_paths,
};
#[cfg(any(test, feature = "internal"))]
use wyrd_spec::registry::{
    ArtifactManifestEntry, RelativeArtifactPath, canonical_artifact_manifest_hash,
};
use wyrd_spec::registry::{BundleArtifactManifest, BundleCardManifest, BundleManifest, BundleMode};

/// One verified artifact payload in a local `WyrdState` bundle.
///
/// Internal inventory: load-time validation checks each payload against it,
/// and the trusted-manifest hash is rebuilt from it. It is not public API.
#[derive(Debug, Clone)]
struct HydratedArtifact {
    /// Server-declared relative path within the Card artifact directory.
    relative_path: String,
    /// Canonical absolute path to the verified local payload.
    local_path: PathBuf,
    /// Server-declared base64-encoded SHA-256 digest.
    #[cfg(any(test, feature = "internal"))]
    sha256: String,
    /// Verified payload byte length.
    #[cfg(any(test, feature = "internal"))]
    size_bytes: u64,
    /// Optional server-declared MIME type.
    #[cfg(any(test, feature = "internal"))]
    content_type: Option<String>,
}

/// Native typed projections retained for the runtime-relevant Card kinds.
///
/// The maps use the same canonical exact `CardRef` keys as the complete Card
/// graph. They deliberately retain no artifact bytes and no runtime clients;
/// the projections are immutable local views over validated bundle envelopes.
#[derive(Default)]
struct TypedCards {
    /// Agent Card holders keyed by exact `CardRef`.
    agents: BTreeMap<String, AgentCard>,
    /// The exact `CardRef` key of each Agent's pinned Prompt, keyed like
    /// `agents`, so navigation formats no key.
    agent_prompts: BTreeMap<String, String>,
    /// Prompt Card holders keyed by exact `CardRef`.
    prompts: BTreeMap<String, PromptCard>,
    /// Model Card holders keyed by exact `CardRef`.
    models: BTreeMap<String, ModelCard>,
    /// Data Card holders keyed by exact `CardRef`.
    data: BTreeMap<String, DataCard>,
}

impl fmt::Debug for TypedCards {
    /// Format typed-card indexes without requiring Python-backed holder types
    /// to implement `Debug`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TypedCards")
            .field("agents", &self.agents.keys().collect::<Vec<_>>())
            .field("agent_prompts", &self.agent_prompts)
            .field("prompts", &self.prompts.keys().collect::<Vec<_>>())
            .field("models", &self.models.keys().collect::<Vec<_>>())
            .field("data", &self.data.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl TypedCards {
    /// Pair the Agent at `key` with the exact Prompt Card its spec pins.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_400_INVALID_STATE_BUNDLE` when no Agent is indexed at
    /// `key`, or its Prompt is inline, an unresolved path, or names no Prompt
    /// Card in this graph.
    fn agent(&self, key: &str) -> Result<HydratedAgent<'_>, WyrdError> {
        let card = self.agents.get(key).ok_or_else(|| {
            state_bundle_error(
                "validated typed Card map is missing its exact CardRef entry",
                json!({ "card_ref_key": key, "expected_kind": CardKind::Agent.wire_name() }),
            )
        })?;
        let prompt_ref = card.spec.prompt.as_card_ref().ok_or_else(|| {
            state_bundle_error(
                "Agent Prompt has no registered Prompt Card identity; re-register and rehydrate",
                json!({ "card_ref_key": key }),
            )
        })?;
        let prompt = self
            .agent_prompts
            .get(key)
            .and_then(|prompt_key| self.prompts.get(prompt_key))
            .ok_or_else(|| {
                state_bundle_error(
                    "Agent prompt target is missing or is not a Prompt Card",
                    json!({ "card_ref_key": key, "card_ref": prompt_ref }),
                )
            })?;
        Ok(HydratedAgent {
            card,
            prompt_ref,
            prompt,
        })
    }
}

/// A hydrated Agent Card paired with the exact Prompt Card it pins.
///
/// Borrowed from the immutable state index: [`HydratedAgent::prompt`] is a
/// local read of the registered Prompt Card the Agent's `prompt` reference
/// names, never a registry call. State construction guarantees every Agent
/// resolves, so a view exists only for a complete relationship.
#[derive(Clone, Copy)]
pub struct HydratedAgent<'a> {
    /// The declarative Agent Card holder.
    card: &'a AgentCard,
    /// The exact UID-bearing reference the Agent pins as its Prompt.
    prompt_ref: &'a CardRef,
    /// The registered Prompt Card `prompt_ref` names in this graph.
    prompt: &'a PromptCard,
}

impl<'a> HydratedAgent<'a> {
    /// Return the declarative Agent Card holder.
    #[must_use]
    pub fn card(&self) -> &'a AgentCard {
        self.card
    }

    /// Return the hydrated Prompt Card this Agent pins.
    #[must_use]
    pub fn prompt(&self) -> &'a PromptCard {
        self.prompt
    }

    /// Return the exact Prompt reference stored in the Agent's spec.
    #[must_use]
    pub fn prompt_ref(&self) -> &'a CardRef {
        self.prompt_ref
    }
}

/// A Card resolved by alias, in the holder its kind's typed accessor returns.
///
/// Kinds without a dedicated holder are served as their stored envelope.
#[derive(Clone, Copy)]
pub enum HydratedCard<'a> {
    /// An Agent paired with its Prompt Card.
    Agent(HydratedAgent<'a>),
    /// A Prompt Card holder.
    Prompt(&'a PromptCard),
    /// A Model Card holder.
    Model(&'a ModelCard),
    /// A Data Card holder.
    Data(&'a DataCard),
    /// Any other kind's stored envelope.
    Envelope(&'a Card),
}

/// Immutable indexes for a validated hydrated Card bundle.
///
/// `HydratedStateIndex` owns the exact-reference, alias, and artifact maps
/// after `WyrdState` has completed filesystem loading and cross-card
/// validation. It indexes the Card relationships loaded from disk; it does
/// not perform the remote graph traversal owned by `wyrd_client::cards`.
#[derive(Debug)]
struct HydratedStateIndex {
    /// Canonical exact-reference key for the Service root.
    root_key: String,
    /// Exact root reference emitted by the hydration producer.
    root_ref: CardRef,
    /// Complete Card envelopes indexed by canonical exact-reference key.
    /// Shared so adapter projections retain the same envelope.
    cards_by_ref: BTreeMap<String, Arc<Card>>,
    /// Exact Card references indexed by their canonical key.
    refs_by_key: BTreeMap<String, CardRef>,
    /// Persisted aliases mapped to canonical exact-reference keys.
    aliases: BTreeMap<String, String>,
    /// Sorted aliases grouped by canonical exact-reference key.
    #[cfg(any(test, feature = "internal"))]
    aliases_by_ref: BTreeMap<String, Vec<String>>,
    /// Verified artifact metadata grouped by canonical exact-reference key.
    #[cfg(any(test, feature = "internal"))]
    artifacts_by_ref: BTreeMap<String, Vec<HydratedArtifact>>,
    /// Confined artifact directories grouped by canonical exact-reference key.
    #[cfg(any(test, feature = "internal"))]
    artifact_dirs_by_ref: BTreeMap<String, PathBuf>,
    /// Native typed Card holders grouped by canonical exact-reference key.
    typed: TypedCards,
}

impl HydratedStateIndex {
    /// Assemble validated Cards, references, aliases, and artifacts into one graph.
    ///
    /// The caller has already loaded every manifest entry and validated the
    /// graph closure. This method performs only deterministic map assembly and
    /// retains a final root-membership check before publishing the graph.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the validated root key is not
    /// present in the assembled Card map.
    fn assemble(
        root_ref: CardRef,
        loaded: Vec<LoadedManifestCard>,
        aliases: BTreeMap<String, String>,
    ) -> Result<Self, WyrdError> {
        let root_key = root_ref.to_string();
        let mut cards_by_ref = BTreeMap::new();
        let mut refs_by_key = BTreeMap::new();
        #[cfg(any(test, feature = "internal"))]
        let mut aliases_by_ref = BTreeMap::<String, Vec<String>>::new();
        #[cfg(any(test, feature = "internal"))]
        let mut artifacts_by_ref = BTreeMap::new();
        #[cfg(any(test, feature = "internal"))]
        let mut artifact_dirs_by_ref = BTreeMap::new();

        for item in loaded {
            let key = item.key;
            refs_by_key.insert(key.clone(), item.card_ref);
            cards_by_ref.insert(key.clone(), Arc::new(item.card));
            #[cfg(any(test, feature = "internal"))]
            {
                let mut item_aliases = item.aliases;
                item_aliases.sort();
                aliases_by_ref.insert(key.clone(), item_aliases);
                if let Some(artifact_dir) = item.artifact_dir {
                    artifact_dirs_by_ref.insert(key.clone(), artifact_dir);
                }
                artifacts_by_ref.insert(key, item.artifacts);
            }
        }
        if !cards_by_ref.contains_key(&root_key) {
            return Err(state_bundle_error(
                "validated root key points to a missing Card",
                json!({ "root": root_ref }),
            ));
        }
        let typed = hydrate_typed_cards(&cards_by_ref)?;
        Ok(Self {
            root_key,
            root_ref,
            cards_by_ref,
            refs_by_key,
            aliases,
            #[cfg(any(test, feature = "internal"))]
            aliases_by_ref,
            #[cfg(any(test, feature = "internal"))]
            artifacts_by_ref,
            #[cfg(any(test, feature = "internal"))]
            artifact_dirs_by_ref,
            typed,
        })
    }

    /// Resolve one persisted alias to its canonical exact-reference key.
    ///
    /// # Errors
    ///
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` when the alias is absent.
    fn resolve_key(&self, alias: &str) -> Result<&str, WyrdError> {
        self.aliases
            .get(alias)
            .map(String::as_str)
            .ok_or_else(|| WyrdError::SdkUnknownAlias {
                message: format!("WyrdState alias {alias:?} is not known"),
                details: json!({
                    "alias": alias,
                    "available_aliases": self.aliases.keys().cloned().collect::<Vec<_>>(),
                }),
            })
    }

    /// Resolve a canonical exact-reference key to its complete Card envelope.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the key is absent from the
    /// validated Card map.
    fn card_by_key(&self, key: &str) -> Result<&Card, WyrdError> {
        self.cards_by_ref.get(key).map(Arc::as_ref).ok_or_else(|| {
            state_bundle_error(
                "validated CardRef key points to a missing Card",
                json!({ "card_ref_key": key }),
            )
        })
    }

    /// Resolve a canonical exact-reference key to its stored Card reference.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the key is absent from the
    /// validated reference map.
    fn card_ref_by_key(&self, key: &str) -> Result<&CardRef, WyrdError> {
        self.refs_by_key.get(key).ok_or_else(|| {
            state_bundle_error(
                "validated CardRef key points to a missing reference",
                json!({ "card_ref_key": key }),
            )
        })
    }

    /// Resolve a canonical exact-reference key to its sorted aliases.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the key is absent from the
    /// validated alias map.
    #[cfg(any(test, feature = "internal"))]
    fn aliases_by_key(&self, key: &str) -> Result<&[String], WyrdError> {
        self.aliases_by_ref
            .get(key)
            .map(Vec::as_slice)
            .ok_or_else(|| {
                state_bundle_error(
                    "validated CardRef key points to missing aliases",
                    json!({ "card_ref_key": key }),
                )
            })
    }

    /// Resolve a canonical exact-reference key to its verified artifacts.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the key is absent from the
    /// validated artifact map.
    #[cfg(any(test, feature = "internal"))]
    fn artifacts_by_key(&self, key: &str) -> Result<&[HydratedArtifact], WyrdError> {
        self.artifacts_by_ref
            .get(key)
            .map(Vec::as_slice)
            .ok_or_else(|| {
                state_bundle_error(
                    "validated CardRef key points to missing artifacts",
                    json!({ "card_ref_key": key }),
                )
            })
    }

    /// Resolve a canonical exact-reference key to its confined artifact directory.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the key is absent from the
    /// validated reference map.
    #[cfg(any(test, feature = "internal"))]
    fn artifact_dir_by_key(&self, key: &str) -> Result<Option<&Path>, WyrdError> {
        if !self.refs_by_key.contains_key(key) {
            return Err(state_bundle_error(
                "validated CardRef key points to a missing reference",
                json!({ "card_ref_key": key }),
            ));
        }
        Ok(self.artifact_dirs_by_ref.get(key).map(PathBuf::as_path))
    }

    /// Compute the canonical artifact-manifest hash for one validated Card.
    ///
    /// The hydrated inventory was verified before this method becomes
    /// reachable. Rebuilding the wire manifest here binds executable-loader
    /// trust to the exact publication rather than to an alias or local bytes.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the exact Card key is absent
    /// or an artifact path is not a valid wire path, and propagates
    /// canonicalization failures from `wyrd-spec`.
    #[cfg(any(test, feature = "internal"))]
    fn artifact_manifest_hash_by_key(&self, key: &str) -> Result<Option<String>, WyrdError> {
        let manifest = self
            .artifacts_by_key(key)?
            .iter()
            .map(|artifact| {
                Ok(ArtifactManifestEntry {
                    relative_path: RelativeArtifactPath::new(&artifact.relative_path)?,
                    sha256: Some(artifact.sha256.clone()),
                    size_bytes: Some(artifact.size_bytes),
                    content_type: artifact.content_type.clone(),
                })
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;
        canonical_artifact_manifest_hash(&manifest)
    }
}

/// The alias of the root Service view `WyrdState::run` opens.
const ROOT_ALIAS: &str = "root";

/// A Verifier bound to a subject, resolved for one execution, borrowing its
/// spec from the hydrated state.
#[derive(Debug)]
pub(crate) struct BoundVerifier<'a> {
    /// The exact Verifier Card version.
    pub(crate) verifier_card_uid: CardUid,
    /// The exact subject Card version it judges.
    pub(crate) card_uid: CardUid,
    /// The building-block Verifier, whose slots fix each input's projection.
    pub(crate) spec: &'a VerifierSpec,
}

/// The server-resolved UID a hydrated reference carries.
///
/// # Errors
/// Returns `WYRD_SDK_400_INVALID_STATE_BUNDLE` when the reference has none,
/// which a server-produced bundle always supplies.
fn required_uid(card_ref: &CardRef) -> Result<CardUid, WyrdError> {
    card_ref.uid.clone().ok_or_else(|| {
        state_bundle_error(
            "a hydrated Card reference carries no UID",
            json!({ "card_ref": card_ref }),
        )
    })
}

/// A complete, local, non-executing Card graph, and its one Bifrost lifetime.
///
/// Cloning a state shares both the hydrated graph and the Bifrost writer: one
/// runtime-owned writer survives every clone, so a clone handed to a task
/// cannot start a second transport or strand the first one's pending batches.
#[derive(Debug, Clone)]
pub struct WyrdState {
    /// Shared immutable hydrated-state index safe to read across state clones.
    index: Arc<HydratedStateIndex>,
    /// The one Bifrost lifetime every observation of every run emits through.
    bifrost: Arc<BifrostLifecycle>,
    /// The client every server call of this state goes through — Bifrost
    /// startup and `observe.verify` — shared by every clone: the client the
    /// state was created with, else one resolved from the ambient
    /// configuration on first use and kept.
    client: Arc<OnceLock<WyrdClient>>,
    /// The caller's client from [`WyrdState::from_path_with`], pinned to the
    /// root and the configured environment only on first use.
    supplied: Option<WyrdClient>,
    /// The configured deployment environment, `None` inside when unknown;
    /// fixed by [`WyrdState::configure`] or by the first implicit use.
    deployment_environment: Arc<OnceLock<Option<String>>>,
}

/// The variable a [`WyrdState`] reads its default deployment environment from.
pub const DEPLOYMENT_ENVIRONMENT_VAR: &str = "WYRD_DEPLOYMENT_ENVIRONMENT";

/// The release and environment [`WyrdState::configure`] fixes for a state.
///
/// Omitted name and version default to the loaded Service; explicit ones must
/// match it. An omitted environment defaults to a non-empty
/// [`DEPLOYMENT_ENVIRONMENT_VAR`], else stays unknown.
#[derive(Debug, Clone, Default)]
pub struct ConfigureOptions {
    /// The loaded Service's `metadata.name`, or `None` for the bundle's.
    pub service_name: Option<String>,
    /// The loaded Service's exact version, or `None` for the bundle's.
    pub service_version: Option<String>,
    /// The workload's deployment environment, or `None` for the default.
    pub deployment_environment: Option<String>,
}

/// How [`WyrdState::declare_with`] declares a graph and prepares its state.
#[derive(Debug, Clone, Default)]
pub struct DeclareOptions {
    /// The client the declaration, the pull, and every later server call of
    /// the state run as; `None` resolves the ambient client once.
    pub client: Option<WyrdClient>,
    /// A caller-owned directory to publish the complete bundle to, which
    /// persists after the state drops and loads offline with
    /// [`WyrdState::from_path`]; an existing bundle there is replaced only
    /// after the new one is complete. `None` loads the graph into memory and
    /// keeps no files, so artifact payloads are not available locally.
    pub bundle_dir: Option<PathBuf>,
}

/// Private filesystem reader for one confined Card bundle root.
///
/// `WyrdState` owns the published immutable graph. This reader owns only the
/// synchronous filesystem assembly context so no bundle path leaks into the
/// public state API or into declarative Card values.
#[derive(Debug)]
struct BundleReader<'a> {
    /// Original root supplied by the caller for structured hydration failures.
    requested_root: &'a Path,
    /// Canonical directory that confines every bundle projection and payload.
    root: PathBuf,
}

/// Establishes the canonical filesystem confinement boundary.
impl<'a> BundleReader<'a> {
    /// Construct a reader for one canonical Card bundle root.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the supplied root cannot be
    /// inspected, is not a directory, or cannot be canonicalized before any
    /// manifest-controlled path is read.
    fn new(bundle: &'a Path) -> Result<Self, WyrdError> {
        Ok(Self {
            requested_root: bundle,
            root: absolute_bundle(bundle)?,
        })
    }

    /// Read the bundle manifest through the fixed confined metadata projection.
    ///
    /// # Errors
    ///
    /// Returns the same stable hydration errors as `WyrdState::from_path` when
    /// metadata is absent, escapes the root, or cannot be decoded.
    fn read_manifest(&self) -> Result<BundleManifest, WyrdError> {
        let metadata_path = self.root.join("metadata.yaml");
        let metadata = fs::symlink_metadata(&metadata_path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                unhydrated_error(&metadata_path, "Card bundle metadata.yaml is absent")
            } else {
                state_bundle_error(
                    "Card bundle metadata.yaml cannot be read",
                    json!({ "path": metadata_path, "source": error.to_string() }),
                )
            }
        })?;
        if !metadata.file_type().is_symlink() && !metadata.is_file() {
            return Err(unhydrated_error(
                &metadata_path,
                "Card bundle metadata.yaml is not a regular file",
            ));
        }
        let metadata_path = confined_existing_file(&self.root, "metadata.yaml")?;
        read_yaml(&metadata_path)
    }
}

impl WyrdState {
    /// Load and validate a complete Card bundle without contacting Wyrd.
    ///
    /// The state has no client yet: its first server call resolves one from
    /// the ambient configuration, as [`WyrdClient::from_global`] does, and keeps
    /// it, so later environment changes do not change its principal.
    ///
    /// # Arguments
    /// * `path` - The Card bundle directory, as [`crate::cards::Cards::pull`]
    ///   publishes it.
    ///
    /// # Errors
    ///
    /// Returns a stable SDK error when the bundle is incomplete, malformed,
    /// internally inconsistent, contains an unconfined path, or preserves a
    /// registration-only sibling reference.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, WyrdError> {
        let reader = BundleReader::new(path.as_ref())?;
        let manifest = reader.read_manifest()?;
        reader.validate_manifest_header(&manifest)?;
        let index = reader.load_index(manifest)?;
        Ok(Self {
            index: Arc::new(index),
            bifrost: Arc::new(BifrostLifecycle::default()),
            client: Arc::new(OnceLock::new()),
            supplied: None,
            deployment_environment: Arc::new(OnceLock::new()),
        })
    }

    /// Load and validate a complete Card bundle whose server calls run as
    /// `client`.
    ///
    /// Identical to [`Self::from_path`], except that the state's identity is
    /// fixed now: Bifrost startup and every `observe.verify` call go through
    /// `client`, and the ambient configuration is never read. The client is
    /// pinned to the bundle's root on first use, as [`Self::client`]
    /// describes, so [`Self::configure`] still applies.
    ///
    /// # Arguments
    /// * `path` - The Card bundle directory.
    /// * `client` - The client every server call of this state and its clones
    ///   is sent through, as its principal.
    ///
    /// # Errors
    /// As [`Self::from_path`].
    pub fn from_path_with(path: impl AsRef<Path>, client: WyrdClient) -> Result<Self, WyrdError> {
        Ok(Self {
            supplied: Some(client),
            ..Self::from_path(path)?
        })
    }

    /// Declare the Card file at a path, or an authored Card graph, and
    /// return the state of its graph, ready to run, as the ambient client.
    ///
    /// The online counterpart of [`Self::from_path`]: one call replaces
    /// [`crate::cards::Cards::declare`], `Cards::pull`, and `from_path`.
    ///
    /// # Arguments
    /// * `input` - The root Card, usually a Service: a Card file, whose
    ///   `./path` references are resolved relative to it and declared with
    ///   it, or an authored Card.
    ///
    /// # Errors
    /// As [`Self::declare_with`].
    ///
    /// # Cancellation
    /// As [`Self::declare_with`].
    pub async fn declare(input: impl Into<Declarable<'_>>) -> Result<Self, WyrdError> {
        Self::declare_with(input, DeclareOptions::default()).await
    }

    /// Declare the Card file at a path, or an authored Card graph, and
    /// return the state of its graph, ready to run, with `options`.
    ///
    /// The input is declared as [`crate::cards::Cards::declare`] describes,
    /// under the registry's usual version rules, so an unchanged rerun
    /// declares nothing new. The declared root's complete graph is then
    /// pulled and loaded with the same validation as [`Self::from_path`].
    /// The declaration, the pull, and every later server call of the state
    /// use one client.
    ///
    /// Without `bundle_dir`, the bundle is pulled into a temporary directory,
    /// loaded into memory, and deleted before this returns; artifact payloads
    /// are not kept, so a graph whose Model or Data payloads must load needs
    /// `bundle_dir`.
    ///
    /// # Arguments
    /// * `input` - The root Card file or authored Card.
    /// * `options` - The client and the optional caller-owned bundle directory.
    ///
    /// # Errors
    /// Returns the client's configuration or credential error,
    /// [`crate::cards::Cards::declare`]'s errors (the loader's or authored
    /// graph's `WYRD_LOADER_400_INVALID_ENVELOPE`, and the registry's
    /// refusal, for example `WYRD_REGISTRY_409_SPEC_DRIFT` or an
    /// authorization refusal), the pull's error, and [`Self::from_path`]'s
    /// errors for the bundle.
    ///
    /// # Cancellation
    /// A failure or a dropped future before the registry accepts the graph
    /// leaves every Artifact already published, as
    /// [`crate::cards::Cards::declare`] describes, and returns no state. After
    /// it accepts the graph, the declaration stays committed, no state is
    /// returned, the temporary directory is removed, and a `bundle_dir` keeps
    /// its prior bundle, as [`crate::cards::Cards::pull`] describes.
    pub async fn declare_with(
        input: impl Into<Declarable<'_>>,
        options: DeclareOptions,
    ) -> Result<Self, WyrdError> {
        let client = match options.client {
            Some(client) => client,
            None => WyrdClient::from_global().map_err(WyrdError::from)?,
        };
        let cards = Cards::connect_with(&client).await?;
        let receipt = cards.declare(input).await?;
        Self::pull_declared(&cards, client, receipt.root, options.bundle_dir).await
    }

    /// Pull the declared `root`'s complete graph and load it as the state of
    /// `client`, into `bundle_dir` or a temporary directory removed before
    /// this returns.
    ///
    /// The tail of [`Self::declare_with`]; it reads and never declares.
    ///
    /// # Errors
    /// Returns the pull's error and [`Self::from_path`]'s errors for the
    /// bundle.
    ///
    /// # Cancellation
    /// Dropping the future removes the temporary directory with everything
    /// staged in it. A `bundle_dir` keeps its prior bundle, because
    /// [`crate::cards::Cards::pull`] publishes by rename, but the pull's
    /// staging directory beside it can remain. The declaration of `root` is
    /// unaffected.
    async fn pull_declared(
        cards: &Cards,
        client: WyrdClient,
        root: CardRef,
        bundle_dir: Option<PathBuf>,
    ) -> Result<Self, WyrdError> {
        let root = CardSelector::exact(root);
        if let Some(bundle_dir) = bundle_dir {
            cards.pull(root, &bundle_dir, BundleMode::Complete).await?;
            return Self::from_path_with(&bundle_dir, client);
        }
        let staging = tempfile::Builder::new()
            .prefix("wyrd-state-")
            .tempdir()
            .map_err(|error| {
                state_bundle_error(
                    "the temporary state directory cannot be created",
                    json!({ "source": error.to_string() }),
                )
            })?;
        let bundle = staging.path().join("bundle");
        cards.pull(root, &bundle, BundleMode::Complete).await?;
        Self::from_path_with(&bundle, client)
    }

    /// Connect this state's one Bifrost writer as the state's client.
    ///
    /// The client is the one the state was created with, else the ambient
    /// one [`WyrdState::from_path`] describes. Startup describes the fixed Drift
    /// observation table before reporting success, so a run can never
    /// enqueue against a missing, unauthorized, or incompatible system table.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_409_BIFROST_ALREADY_STARTED` when this state (or any
    /// clone of it) already started Bifrost, `WYRD_SDK_409_BIFROST_CLOSED`
    /// after a successful shutdown, the client configuration or credential
    /// error, the transport error from the connect, and the server's error for
    /// either fixed table.
    ///
    /// # Cancellation
    /// Abandoning the future releases the start claim, so a later
    /// `start_bifrost` on the same state is accepted rather than refused.
    pub async fn start_bifrost(&self) -> Result<(), WyrdError> {
        self.start_bifrost_with_config(None, QueueConfig::default())
            .await
    }

    /// Connect this state's one Bifrost writer with an active write table.
    ///
    /// `table` is the handle's active write binding, the table
    /// `run.bifrost().write(row)` writes, in place of a sole declared table;
    /// it never replaces a fixed system table. The queue keeps its default configuration;
    /// [`WyrdState::start_bifrost_with_config`] is the configured form.
    ///
    /// # Arguments
    /// * `table` - The handle's active write table, or `None` for none.
    ///
    /// # Errors
    /// As [`WyrdState::start_bifrost`].
    ///
    /// # Cancellation
    /// As [`WyrdState::start_bifrost`].
    pub async fn start_bifrost_with(&self, table: Option<TableConfig>) -> Result<(), WyrdError> {
        self.start_bifrost_with_config(table, QueueConfig::default())
            .await
    }

    /// Connect this state's one Bifrost writer with an active write table and
    /// queue configuration.
    ///
    /// Calls [`Bifrost::connect_with`] over the state's client with `table`
    /// and `queue` as its [`BifrostOptions`], under the same start claim.
    ///
    /// # Arguments
    /// * `table` - The handle's active write table, or `None`, with the
    ///   meaning described on [`WyrdState::start_bifrost_with`].
    /// * `queue` - Bounds the one producer queue every run of this state
    ///   shares.
    ///
    /// # Errors
    /// As [`WyrdState::start_bifrost`], plus the queue-configuration refusal of
    /// [`Bifrost::connect_with`].
    ///
    /// # Cancellation
    /// As [`WyrdState::start_bifrost`].
    pub async fn start_bifrost_with_config(
        &self,
        table: Option<TableConfig>,
        queue: QueueConfig,
    ) -> Result<(), WyrdError> {
        let _gate = self.bifrost.start_gate().await;
        self.start_gated(table, queue).await
    }

    /// Claim, connect, and publish the writer; the caller holds the start
    /// gate.
    ///
    /// # Errors
    /// As [`WyrdState::start_bifrost_with_config`].
    ///
    /// # Cancellation
    /// Abandoning the future before the writer is published drops the
    /// unpublished writer and releases the claim, so the next start or first
    /// write retries startup from scratch; after shutdown the state stays
    /// closed instead.
    async fn start_gated(
        &self,
        table: Option<TableConfig>,
        queue: QueueConfig,
    ) -> Result<(), WyrdError> {
        let claim = self.bifrost.claim()?;
        let client = self.client()?;
        let chosen = table.is_some();
        let bifrost = Bifrost::connect_with(client, BifrostOptions { table, queue }).await?;
        self.complete_start(claim, bifrost, chosen).await
    }

    /// Activate the sole declared table unless the caller chose one, then
    /// publish the started writer.
    ///
    /// A root Service that declares exactly one table makes it the active
    /// table, so `run.bifrost().write(row)` needs no table name. With none,
    /// or several, nothing is activated: the caller binds one with
    /// [`WyrdState::start_bifrost_with`] or [`WyrdState::use_table_by_name`].
    ///
    /// # Errors
    /// The server's describe error for the declared table, then as
    /// [`StartClaim::complete`].
    async fn complete_start(
        &self,
        claim: StartClaim<'_>,
        bifrost: Bifrost,
        chosen: bool,
    ) -> Result<(), WyrdError> {
        if !chosen && let Some(table) = self.sole_declared_table() {
            bifrost.use_table_by_name(&table).await?;
        }
        claim.complete(bifrost).await
    }

    /// The fully-qualified name of the root Service's only declared table.
    fn sole_declared_table(&self) -> Option<String> {
        match &self.service().spec {
            Spec::Service(service) => match service.tables.as_slice() {
                [table] => Some(format!("bifrost.datasets.{}", table.name)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Bind the registered `<namespace>.<name>` table as the active table
    /// that `run.bifrost().write(row)` writes, describing it first.
    ///
    /// This is [`Bifrost::use_table_by_name`] on the state's one writer: the
    /// previous table's producer keeps draining, so switching strands no
    /// buffered row. Every run of this state shares the active table; a
    /// caller writing several tables concurrently names each one with
    /// `run.bifrost().write_to(table, row)` instead.
    ///
    /// # Arguments
    /// * `fqn` - The registered table's `<namespace>.<name>`.
    ///
    /// # Errors
    /// Returns the errors of [`WyrdState::start_bifrost`] when no writer is
    /// running yet, `WYRD_SDK_409_BIFROST_CLOSED` after shutdown, and the
    /// server's describe error for an unknown, unauthorized, or unavailable
    /// table.
    ///
    /// # Cancellation
    /// Abandoning the future during the describe leaves the active table
    /// unchanged.
    pub async fn use_table_by_name(&self, fqn: &str) -> Result<(), WyrdError> {
        let started = self.bifrost_writer().await?;
        Ok(started.bifrost.use_table_by_name(fqn).await?)
    }

    /// The client this state's server calls go through.
    ///
    /// The client the state was created with when there is one; otherwise one
    /// is resolved from the ambient configuration on first use and kept for
    /// every clone, as [`WyrdClient::from_global`] resolves it. Resolution
    /// performs no network IO.
    ///
    /// Either way the client runs as the bundle's exact root
    /// ([`WyrdClient::for_workload`]), so the state's evidence is attributed
    /// to the Service it loaded; a component's [`Run`] view changes only the
    /// subject, never this context.
    ///
    /// # Errors
    /// Returns the client configuration error when the global config file
    /// cannot be read or parsed, or the credential resolution error.
    pub fn client(&self) -> Result<&WyrdClient, WyrdError> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = match &self.supplied {
            Some(client) => client.clone(),
            None => WyrdClient::from_global().map_err(WyrdError::from)?,
        };
        let client = self.pinned(client);
        Ok(self.client.get_or_init(|| client))
    }

    /// `client` bound to this state's root UID and configured environment, or
    /// unchanged when the bundle carries no root or the client already runs
    /// in exactly that context.
    fn pinned(&self, client: WyrdClient) -> WyrdClient {
        let environment = self.deployment_environment();
        match &self.root_ref().uid {
            Some(uid)
                if client.workload_uid() != Some(uid)
                    || client.deployment_environment() != environment =>
            {
                client.for_service(uid.clone(), environment.map(str::to_owned))
            }
            _ => client,
        }
    }

    /// Fix this state's Service release and deployment environment before
    /// its first use.
    ///
    /// Local and synchronous: no registration, authentication, or other
    /// network IO. Every clone shares the result, and a separately loaded
    /// state keeps its own. Without a call, the first Run, client, Bifrost,
    /// telemetry, or shutdown use applies the same defaults.
    ///
    /// # Arguments
    /// * `options` - The explicit name, version, and environment.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_409_STATE_CONFIG_FROZEN` once configuration is fixed,
    /// even after shutdown, and `WYRD_CLIENT_400_CONFIG_INVALID` for an empty
    /// field or a name or version that does not match the loaded Service.
    pub fn configure(&self, options: ConfigureOptions) -> Result<(), WyrdError> {
        self.configure_in(options, &Environment::Process)
    }

    /// [`Self::configure`] reading its default environment from `environment`.
    ///
    /// # Errors
    /// As [`Self::configure`].
    fn configure_in(
        &self,
        options: ConfigureOptions,
        environment: &Environment,
    ) -> Result<(), WyrdError> {
        let frozen = || WyrdError::SdkStateConfigFrozen {
            message: "WyrdState configuration is already fixed by configure or first use"
                .to_owned(),
            details: json!({ "root": self.root_ref() }),
        };
        if self.deployment_environment.get().is_some() {
            return Err(frozen());
        }
        let root = self.root_ref();
        for (field, value, expected) in [
            (
                "service_name",
                options.service_name.as_deref(),
                Some(root.name.as_str()),
            ),
            (
                "service_version",
                options.service_version.as_deref(),
                Some(root.version.as_str()),
            ),
            (
                "deployment_environment",
                options.deployment_environment.as_deref(),
                None,
            ),
        ] {
            let reason = match (value, expected) {
                (Some(""), _) => "must not be empty".to_owned(),
                (Some(value), Some(expected)) if value != expected => {
                    format!("must match the loaded Service's {expected:?}")
                }
                _ => continue,
            };
            return Err(WyrdClientError::Config {
                field: field.to_owned(),
                reason,
            }
            .into());
        }
        let deployment_environment = options
            .deployment_environment
            .or_else(|| environment.var(DEPLOYMENT_ENVIRONMENT_VAR));
        self.deployment_environment
            .set(deployment_environment)
            .map_err(|_| frozen())
    }

    /// The configured deployment environment, or `None` when unknown.
    ///
    /// Reading it is a use: an unconfigured state fixes its defaults here, as
    /// [`Self::configure`] describes.
    #[must_use]
    pub fn deployment_environment(&self) -> Option<&str> {
        self.deployment_environment
            .get_or_init(|| Environment::Process.var(DEPLOYMENT_ENVIRONMENT_VAR))
            .as_deref()
    }

    /// Resolve the Verifier named `name` bound in `verified_by` to `subject`.
    ///
    /// A subject's bindings are the root Service's own when it is the root,
    /// those of every Service component occurrence that references it, and a
    /// standalone Agent's own. Each bound Verifier is in the hydrated graph,
    /// so resolution is a local lookup with no network IO.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_404_UNKNOWN_VERIFIER` when no bound Verifier has that
    /// name, and `WYRD_SDK_400_INVALID_STATE_BUNDLE` when a bound Verifier or
    /// the subject is absent from the graph or carries no UID.
    pub(crate) fn bound_verifier(
        &self,
        subject: &CardRef,
        name: &str,
    ) -> Result<BoundVerifier<'_>, WyrdError> {
        let subject_key = subject.to_string();
        let service = match &self.service().spec {
            Spec::Service(service) => Some(service),
            _ => None,
        };
        let root = service
            .filter(|_| subject_key == self.index.root_key)
            .map(|service| service.verified_by.as_slice())
            .unwrap_or_default();
        let components = service
            .map(|service| service.components.as_slice())
            .unwrap_or_default()
            .iter()
            .filter(|component| component.card_ref.as_card_ref() == Some(subject))
            .flat_map(|component| &component.verified_by);
        let agent = match &self.index.card_by_key(&subject_key)?.spec {
            Spec::Agent(agent) => agent.verified_by.as_slice(),
            _ => &[],
        };
        let bindings = root.iter().chain(components).chain(agent);
        for binding in bindings {
            // The graph keys each Card by its own reference, so a bound Card's
            // name is its reference's: only a matching binding is looked up.
            let Some(verifier_ref) = binding
                .verifier
                .as_card_ref()
                .filter(|verifier_ref| verifier_ref.name.as_str() == name)
            else {
                continue;
            };
            let card = self.index.card_by_key(&verifier_ref.to_string())?;
            let Spec::Verifier(spec) = &card.spec else {
                return Err(state_bundle_error(
                    "a verified_by binding names a Card that is not a Verifier",
                    json!({ "verifier": verifier_ref }),
                ));
            };
            return Ok(BoundVerifier {
                verifier_card_uid: required_uid(verifier_ref)?,
                card_uid: required_uid(subject)?,
                spec,
            });
        }
        Err(WyrdError::SdkUnknownVerifier {
            message: format!("no Verifier named {name:?} is bound to {subject}"),
            details: json!({ "verifier": name, "subject": subject }),
        })
    }

    /// Open one invocation over this state, targeting the root Service Card.
    ///
    /// Local only: no network IO, no server-side Run resource, and no Verifier
    /// execution. The run mints a UUIDv7 `run_id` that every view of it shares.
    #[must_use]
    pub fn run(&self) -> Run {
        let _ = self.deployment_environment();
        Run::new(self.clone(), ROOT_ALIAS.to_owned(), self.root_ref().clone())
    }

    /// Open one invocation over this state whose first view observes `alias`.
    ///
    /// The concise single-Card form of `run().for_card(alias)`: the alias is
    /// resolved locally in the hydrated graph before the run mints its UUIDv7
    /// `run_id`, so no root view is constructed. Later [`Run::for_card`] views
    /// share that `run_id`. No network IO and no server-side Run resource.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias of the Card the run's first view observes.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` when the alias is not registered in
    /// this bundle; nothing is opened.
    pub fn run_for_card(&self, alias: &str) -> Result<Run, WyrdError> {
        let subject = self.card_ref(alias)?.clone();
        let _ = self.deployment_environment();
        Ok(Run::new(self.clone(), alias.to_owned(), subject))
    }

    /// Drain every producer of this state's writer without closing it.
    ///
    /// The explicit durability barrier a test or a finite job uses; ordinary
    /// callers drain once at [`WyrdState::shutdown`]. A state that never
    /// started Bifrost has nothing to drain and succeeds.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_409_BIFROST_CLOSED` after shutdown and the first
    /// producer or sink failure from the drain.
    ///
    /// # Cancellation
    /// The drain runs on a blocking thread. Abandoning the future stops the
    /// wait, not the drain: batches already sent may still be acknowledged and
    /// nothing is rolled back. Call `flush` again to wait for the barrier.
    pub async fn flush(&self) -> Result<(), WyrdError> {
        self.bifrost.flush().await
    }

    /// Drain every producer of this state's writer and close it to writes.
    ///
    /// Graceful shutdown is the durability barrier: queue admission is not a
    /// Scribe acknowledgement, so an abrupt exit before this resolves can lose
    /// pending rows. A drain failure is ambiguous, so the writer is kept and
    /// the caller retries `shutdown` on the same state rather than replacing a
    /// writer that may still hold batches. A never-started state has nothing to
    /// drain; it succeeds and closes, so every successful shutdown is terminal.
    ///
    /// # Errors
    /// Returns the first producer or sink failure from the drain.
    pub async fn shutdown(&self) -> Result<(), WyrdError> {
        let _ = self.deployment_environment();
        self.bifrost.shutdown().await
    }

    /// Start Bifrost over an already-assembled writer, for server-free tests.
    ///
    /// Takes the same `StartClaim` and runs the same fixed-table describes as
    /// the public doors, so the lifecycle under test is the production one; only
    /// the ingest sink is a mock, which is what lets a unit lane prove startup
    /// without dialling a gRPC channel.
    ///
    /// # Errors
    /// As [`WyrdState::start_bifrost`].
    #[cfg(test)]
    pub(crate) async fn adopt_started_bifrost_for_test(
        &self,
        bifrost: Bifrost,
    ) -> Result<(), WyrdError> {
        let chosen = bifrost.table().is_some();
        self.complete_start(self.bifrost.claim()?, bifrost, chosen)
            .await
    }

    /// The writer, started with the default configuration if this state
    /// has none yet.
    ///
    /// Writes call this so no caller has to start Bifrost first. A start in
    /// flight, explicit or from another write, is awaited rather than
    /// repeated; a failed start is returned and the next write tries again.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_409_BIFROST_CLOSED` after shutdown, and otherwise
    /// the errors of [`WyrdState::start_bifrost`].
    ///
    /// # Cancellation
    /// As [`WyrdState::start_bifrost`].
    pub(crate) async fn bifrost_writer(&self) -> Result<Arc<StartedBifrost>, WyrdError> {
        if let Some(started) = self.bifrost.current()? {
            return Ok(started);
        }
        let _gate = self.bifrost.start_gate().await;
        if let Some(started) = self.bifrost.current()? {
            return Ok(started);
        }
        self.start_gated(None, QueueConfig::default()).await?;
        Ok(self
            .bifrost
            .current()?
            .expect("a completed start published its writer"))
    }

    /// The started writer, or `None` before any start.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_409_BIFROST_CLOSED` after shutdown.
    pub(crate) fn running_bifrost(&self) -> Result<Option<Arc<StartedBifrost>>, WyrdError> {
        self.bifrost.current()
    }

    /// Point-in-time bounded-ownership accounting for this state's one writer.
    ///
    /// Test-harness only: a capacity benchmark samples `owned_bytes` while
    /// runs emit through the state, which a separately connected `Bifrost`
    /// cannot see because it owns a different writer. Reads atomics; no IO.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_409_BIFROST_CLOSED` after shutdown; `None` means no
    /// writer has started.
    #[cfg(any(test, feature = "internal"))]
    pub fn bifrost_metrics(&self) -> Result<Option<crate::bifrost::BifrostMetrics>, WyrdError> {
        Ok(self
            .running_bifrost()?
            .map(|started| started.bifrost.metrics()))
    }

    /// Return the exact root Card reference.
    #[must_use]
    pub fn root_ref(&self) -> &CardRef {
        &self.index.root_ref
    }

    /// Return the stored root Service Card envelope.
    ///
    /// # Panics
    /// Panics only if the private graph invariant established by `from_path`
    /// is violated after construction.
    #[must_use]
    pub fn service(&self) -> &Card {
        self.index
            .card_by_key(&self.index.root_key)
            .expect("validated hydrated state index root key must identify a Card")
    }

    /// Return all persisted aliases in stable sorted order.
    pub fn aliases(&self) -> impl Iterator<Item = &str> {
        self.index.aliases.keys().map(String::as_str)
    }

    /// Resolve an alias to its stored complete Card envelope.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias to resolve.
    ///
    /// # Errors
    ///
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias or an
    /// invalid-state-bundle error if a validated alias index is inconsistent.
    pub fn card(&self, alias: &str) -> Result<&Card, WyrdError> {
        let key = self.index.resolve_key(alias)?;
        self.index.card_by_key(key).map_err(|_| {
            state_bundle_error(
                "validated alias points to a missing Card",
                json!({ "alias": alias, "card_ref_key": key }),
            )
        })
    }

    /// Resolve an alias to its exact Card reference.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias to resolve.
    ///
    /// # Errors
    ///
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias or an
    /// invalid-state-bundle error if a validated reference index is inconsistent.
    pub fn card_ref(&self, alias: &str) -> Result<&CardRef, WyrdError> {
        let key = self.index.resolve_key(alias)?;
        self.index.card_ref_by_key(key).map_err(|_| {
            state_bundle_error(
                "validated alias points to a missing Card reference",
                json!({ "alias": alias, "card_ref_key": key }),
            )
        })
    }

    /// Return all aliases registered for an exact Card reference.
    ///
    /// # Arguments
    /// * `card_ref` - The exact Card reference whose aliases are listed.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the reference is not present
    /// in the validated graph indexes.
    #[cfg(any(test, feature = "internal"))]
    pub fn aliases_for(&self, card_ref: &CardRef) -> Result<&[String], WyrdError> {
        let key = card_ref.to_string();
        self.index.aliases_by_key(&key).map_err(|_| {
            state_bundle_error(
                "requested CardRef is not a member of this WyrdState graph",
                json!({ "card_ref": card_ref }),
            )
        })
    }

    /// Return the confined artifact directory for an alias, when non-empty.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias whose artifact directory is returned.
    ///
    /// # Errors
    ///
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias or an
    /// invalid-state-bundle error if the artifact index is inconsistent.
    #[cfg(any(test, feature = "internal"))]
    pub fn artifact_dir(&self, alias: &str) -> Result<Option<&Path>, WyrdError> {
        let key = self.index.resolve_key(alias)?;
        self.artifact_dir_by_key(key)
    }

    /// Resolve an alias to its hydrated Agent Card and pinned Prompt Card.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias of an Agent Card.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias,
    /// `WYRD_SDK_400_CARD_KIND_MISMATCH` when the alias names another kind,
    /// or `WYRD_SDK_400_INVALID_STATE_BUNDLE` when a validated typed index is
    /// internally inconsistent.
    pub fn agent(&self, alias: &str) -> Result<HydratedAgent<'_>, WyrdError> {
        let key = self.typed_key(alias, &CardKind::Agent)?;
        self.index.typed.agent(key)
    }

    /// Resolve an alias to the kind-appropriate hydrated Card.
    ///
    /// Agents, Prompts, Models, and Data return the same holder their
    /// typed accessor returns; every other kind returns its stored envelope.
    /// The lookup is a local index read with no IO.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias to resolve.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias or
    /// `WYRD_SDK_400_INVALID_STATE_BUNDLE` when a validated index is
    /// internally inconsistent.
    pub fn get(&self, alias: &str) -> Result<HydratedCard<'_>, WyrdError> {
        Ok(match self.card_ref(alias)?.kind {
            CardKind::Agent => HydratedCard::Agent(self.agent(alias)?),
            CardKind::Prompt => HydratedCard::Prompt(self.prompt(alias)?),
            CardKind::Model => HydratedCard::Model(self.model(alias)?),
            CardKind::Data => HydratedCard::Data(self.data(alias)?),
            _ => HydratedCard::Envelope(self.card(alias)?),
        })
    }

    /// Resolve an alias to a native Prompt Card holder.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias of a Prompt Card.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias,
    /// `WYRD_SDK_400_CARD_KIND_MISMATCH` when the alias names another kind,
    /// or `WYRD_SDK_400_INVALID_STATE_BUNDLE` when a validated typed index is
    /// internally inconsistent.
    pub fn prompt(&self, alias: &str) -> Result<&PromptCard, WyrdError> {
        let key = self.typed_key(alias, &CardKind::Prompt)?;
        self.index
            .typed
            .prompts
            .get(key)
            .ok_or_else(|| typed_map_invariant(alias, key, &CardKind::Prompt))
    }

    /// Resolve an alias to a native Model Card holder.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias of a Model Card.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias,
    /// `WYRD_SDK_400_CARD_KIND_MISMATCH` when the alias names another kind,
    /// or `WYRD_SDK_400_INVALID_STATE_BUNDLE` when a validated typed index is
    /// internally inconsistent.
    pub fn model(&self, alias: &str) -> Result<&ModelCard, WyrdError> {
        let key = self.typed_key(alias, &CardKind::Model)?;
        self.index
            .typed
            .models
            .get(key)
            .ok_or_else(|| typed_map_invariant(alias, key, &CardKind::Model))
    }

    /// Resolve an alias to a native Data Card holder.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias of a Data Card.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias,
    /// `WYRD_SDK_400_CARD_KIND_MISMATCH` when the alias names another kind,
    /// or `WYRD_SDK_400_INVALID_STATE_BUNDLE` when a validated typed index is
    /// internally inconsistent.
    pub fn data(&self, alias: &str) -> Result<&DataCard, WyrdError> {
        let key = self.typed_key(alias, &CardKind::Data)?;
        self.index
            .typed
            .data
            .get(key)
            .ok_or_else(|| typed_map_invariant(alias, key, &CardKind::Data))
    }

    /// Resolve an alias to the pure Verifier spec borrowed from its envelope.
    ///
    /// Returns the declarative building blocks directly: `inputs`, `steps`,
    /// `requirements`, `decide`, `context_capture`, and `order_by`. Drift and Agent
    /// judging are requirement check kinds inside those blocks, so one
    /// accessor covers every Verifier and no per-check accessor exists.
    ///
    /// # Arguments
    /// * `alias` - The bundle alias of a Verifier Card.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` for an unknown alias,
    /// `WYRD_SDK_400_CARD_KIND_MISMATCH` when the alias names another kind,
    /// or `WYRD_SDK_400_INVALID_STATE_BUNDLE` for an inconsistent envelope.
    pub fn verifier(&self, alias: &str) -> Result<&VerifierSpec, WyrdError> {
        self.spec_of_kind(alias, &CardKind::Verifier, |spec| match spec {
            Spec::Verifier(spec) => Some(spec),
            _ => None,
        })
    }

    /// Resolve an alias to a typed-holder key and enforce its exact Card kind.
    ///
    /// # Errors
    /// Returns the shared unknown-alias, kind-mismatch, or invalid-state-bundle
    /// error when the lookup or immutable graph invariant fails.
    fn typed_key(&self, alias: &str, expected: &CardKind) -> Result<&str, WyrdError> {
        let key = self.index.resolve_key(alias)?;
        let card_ref = self.index.card_ref_by_key(key)?;
        if &card_ref.kind != expected {
            return Err(WyrdError::SdkCardKindMismatch {
                message: format!("alias `{alias}` is not a {} Card", expected.wire_name()),
                details: json!({
                    "alias": alias,
                    "expected_kind": expected.wire_name(),
                    "actual_kind": card_ref.kind.wire_name(),
                    "card_ref": card_ref,
                }),
            });
        }
        Ok(key)
    }

    /// Borrow one pure spec after applying the same exact-kind check as holder
    /// accessors.
    ///
    /// # Errors
    ///
    /// Returns `WYRD_SDK_404_UNKNOWN_ALIAS` when the alias is absent,
    /// `WYRD_SDK_400_CARD_KIND_MISMATCH` when the exact `CardRef` names another
    /// kind, or `WYRD_SDK_400_INVALID_STATE_BUNDLE` when the validated
    /// envelope and its spec variant disagree.
    fn spec_of_kind<T, F>(
        &self,
        alias: &str,
        expected: &CardKind,
        extract: F,
    ) -> Result<&T, WyrdError>
    where
        F: FnOnce(&Spec) -> Option<&T>,
    {
        let key = self.typed_key(alias, expected)?;
        let card = self.index.card_by_key(key)?;
        extract(&card.spec).ok_or_else(|| {
            state_bundle_error(
                "Card envelope kind and spec variant disagree",
                json!({
                    "alias": alias,
                    "expected_kind": expected.wire_name(),
                    "actual_kind": card.kind.wire_name(),
                    "card_ref": self.index.card_ref_by_key(key).ok(),
                }),
            )
        })
    }

    /// Iterate over every loaded Card keyed by its canonical exact `CardRef`.
    ///
    /// Each Card is the state's shared envelope, so an adapter projection
    /// can retain it without copying.
    #[cfg(any(test, feature = "internal"))]
    pub fn cards(&self) -> impl Iterator<Item = (&str, &Arc<Card>)> {
        self.index
            .cards_by_ref
            .iter()
            .map(|(key, card)| (key.as_str(), card))
    }

    /// Iterate over loaded Cards of one kind keyed by exact `CardRef`.
    ///
    /// # Arguments
    /// * `kind` - The Card kind to keep.
    #[cfg(any(test, feature = "internal"))]
    pub fn cards_of_kind(&self, kind: CardKind) -> impl Iterator<Item = (&str, &Arc<Card>)> {
        self.index
            .cards_by_ref
            .iter()
            .filter(move |(_, card)| card.kind == kind)
            .map(|(key, card)| (key.as_str(), card))
    }

    /// Resolve a canonical exact `CardRef` key to its stored reference.
    ///
    /// # Arguments
    /// * `key` - A canonical exact `CardRef` string, as [`WyrdState::cards`] yields it.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the key is absent from the
    /// validated Card index.
    #[cfg(any(test, feature = "internal"))]
    pub fn card_ref_by_key(&self, key: &str) -> Result<&CardRef, WyrdError> {
        self.index.card_ref_by_key(key)
    }

    /// Resolve a canonical exact `CardRef` key to its aliases.
    ///
    /// # Arguments
    /// * `key` - A canonical exact `CardRef` string, as [`WyrdState::cards`] yields it.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the key is absent from the
    /// validated alias index.
    #[cfg(any(test, feature = "internal"))]
    pub fn aliases_by_key(&self, key: &str) -> Result<&[String], WyrdError> {
        self.index.aliases_by_key(key)
    }

    /// Resolve a canonical exact `CardRef` key to its artifact directory.
    ///
    /// # Arguments
    /// * `key` - A canonical exact `CardRef` string, as [`WyrdState::cards`] yields it.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the key is absent from the
    /// validated graph indexes.
    #[cfg(any(test, feature = "internal"))]
    pub fn artifact_dir_by_key(&self, key: &str) -> Result<Option<&Path>, WyrdError> {
        self.index.artifact_dir_by_key(key)
    }

    /// Return the canonical artifact-manifest hash for an exact indexed Card.
    ///
    /// Python hydration calls this only after native bundle validation and
    /// before an executable serializer can run. `None` means the Card has no
    /// declared artifacts.
    ///
    /// # Arguments
    /// * `key` - A canonical exact `CardRef` string, as [`WyrdState::cards`] yields it.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle or canonicalization error when the
    /// validated index cannot reproduce the Card artifact manifest.
    #[cfg(any(test, feature = "internal"))]
    pub fn artifact_manifest_hash_by_key(&self, key: &str) -> Result<Option<String>, WyrdError> {
        self.index.artifact_manifest_hash_by_key(key)
    }
}

/// Validates bundle metadata and assembles its exact Card graph.
impl BundleReader<'_> {
    /// Validate bundle-level hydration mode, counts, and Service root identity.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error for unsupported headers, count
    /// mismatches, non-Service roots, or roots without exact identity.
    fn validate_manifest_header(&self, manifest: &BundleManifest) -> Result<(), WyrdError> {
        if manifest.api_version != "wyrd/bundle/v1" {
            return Err(state_bundle_error(
                "unsupported Card bundle apiVersion",
                json!({ "path": self.requested_root, "api_version": manifest.api_version }),
            ));
        }
        if manifest.mode == BundleMode::MetadataOnly {
            return Err(unhydrated_error(
                self.requested_root,
                "Card bundle contains metadata only and cannot be used as runtime state",
            ));
        }
        if manifest.cards.is_empty()
            || manifest.card_count != manifest.cards.len()
            || manifest.artifact_count
                != manifest
                    .cards
                    .iter()
                    .map(|card| card.artifacts.len())
                    .sum::<usize>()
            || manifest.downloaded_artifact_count != manifest.artifact_count
        {
            return Err(state_bundle_error(
                "Card bundle manifest counts are inconsistent",
                json!({
                    "path": self.requested_root,
                    "card_count": manifest.card_count,
                    "actual_card_count": manifest.cards.len(),
                    "artifact_count": manifest.artifact_count,
                    "downloaded_artifact_count": manifest.downloaded_artifact_count,
                }),
            ));
        }
        if manifest.root.kind != CardKind::Service {
            return Err(state_bundle_error(
                "Card bundle root must be a Service Card",
                json!({ "root": manifest.root }),
            ));
        }
        if manifest.root.uid.is_none() {
            return Err(state_bundle_error(
                "Card bundle root must have an exact UID",
                json!({ "root": manifest.root }),
            ));
        }
        Ok(())
    }

    /// Load all manifest entries, validate graph closure, and publish a graph.
    ///
    /// Loading is deliberately two-pass: all exact Card identities and aliases
    /// are collected before spec and relationship references are checked. This
    /// allows forward references while keeping the final `HydratedStateIndex` immutable.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle or unhydrated-artifact error when any
    /// Card projection, reference, relationship, artifact, or root is invalid.
    fn load_index(&self, manifest: BundleManifest) -> Result<HydratedStateIndex, WyrdError> {
        let mut loaded = Vec::with_capacity(manifest.cards.len());
        let mut known = BTreeSet::new();
        let mut aliases = BTreeMap::new();

        for entry in &manifest.cards {
            let item = self.load_manifest_card(entry)?;
            if !known.insert(item.key.clone()) {
                return Err(invalid_duplicate_ref(&item.card_ref));
            }
            for alias in &item.aliases {
                if let Some(existing) = aliases.insert(alias.clone(), item.key.clone()) {
                    return Err(conflicting_alias(alias, &existing, &item.key));
                }
            }
            loaded.push(item);
        }

        for item in &loaded {
            Self::validate_spec_refs(&item.card, &known)?;
            Self::validate_relationships(&item.card, &aliases, &known)?;
        }

        Self::validate_root(&manifest.root, &loaded)?;
        Self::validate_reachable_from_root(&manifest.root, &loaded)?;
        HydratedStateIndex::assemble(manifest.root, loaded, aliases)
    }

    /// Load and verify one Card, relationship, alias, and artifact projection.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle or unhydrated-artifact error when a
    /// projection is missing, mismatched, malformed, unconfined, or unverifiable.
    fn load_manifest_card(
        &self,
        entry: &BundleCardManifest,
    ) -> Result<LoadedManifestCard, WyrdError> {
        let card_path = confined_existing_file(&self.root, &entry.card_path)?;
        let relationships_path = confined_existing_file(&self.root, &entry.relationships_path)?;
        let inventory_path = confined_existing_file(&self.root, &entry.artifact_inventory_path)?;
        let card: Card = read_yaml(&card_path)?;
        if card.api_version.as_str() != ApiVersion::V1 {
            return Err(state_bundle_error(
                "hydrated Card does not use apiVersion wyrd/v1",
                json!({ "path": card_path, "api_version": card.api_version }),
            ));
        }
        let relationships: Relationships = read_yaml(&relationships_path)?;
        let inventory: Vec<BundleArtifactManifest> = read_yaml(&inventory_path)?;
        if relationships != card.relationships {
            return Err(state_bundle_error(
                "hydrated relationship projection does not match its Card envelope",
                json!({ "card_path": card_path, "relationships_path": relationships_path }),
            ));
        }
        if inventory != entry.artifacts {
            return Err(state_bundle_error(
                "hydrated artifact inventory projection does not match its manifest",
                json!({ "card_path": card_path, "inventory_path": inventory_path }),
            ));
        }
        let card_ref = exact_card_ref(&card, &card_path)?;
        if card_ref != entry.card_ref {
            return Err(state_bundle_error(
                "hydrated Card envelope does not match its manifest CardRef",
                json!({ "card_path": card_path, "manifest_card_ref": entry.card_ref, "actual_card_ref": card_ref }),
            ));
        }
        if card_ref.uid.is_none() {
            return Err(state_bundle_error(
                "hydrated Card is missing its required UID",
                json!({ "card_ref": card_ref, "card_path": card_path }),
            ));
        }

        let mut artifacts = Vec::with_capacity(entry.artifacts.len());
        for artifact in &entry.artifacts {
            artifacts.push(self.validate_artifact(artifact)?);
        }
        let artifact_dir = if artifacts.is_empty() {
            None
        } else {
            let card_dir = card_path.parent().ok_or_else(|| {
                state_bundle_error(
                    "hydrated Card path has no parent directory",
                    json!({ "path": card_path }),
                )
            })?;
            let artifact_dir = confined_existing_dir(
                &self.root,
                &relative_path(&self.root, &card_dir.join("artifacts"))?,
            )?;
            for artifact in &artifacts {
                let expected = artifact_dir.join(&artifact.relative_path);
                if artifact.local_path != expected {
                    return Err(state_bundle_error(
                        "hydrated artifact payload is outside its Card artifact directory",
                        json!({ "relative_path": artifact.relative_path, "local_path": artifact.local_path, "artifact_dir": artifact_dir }),
                    ));
                }
            }
            Some(artifact_dir)
        };

        for alias in &entry.aliases {
            validate_alias(alias)?;
            let alias_path = confined_existing_file(&self.root, &format!("aliases/{alias}.yaml"))?;
            let record: AliasRecord = read_yaml(&alias_path)?;
            if record.alias != *alias
                || record.card_ref != card_ref
                || record.card_path != entry.card_path
            {
                return Err(state_bundle_error(
                    "hydrated alias projection does not match its Card manifest",
                    json!({ "alias": alias, "alias_path": alias_path, "card_ref": card_ref }),
                ));
            }
        }

        // The directory and artifacts are validated above either way; only
        // the `internal` introspection surface retains them.
        #[cfg(not(any(test, feature = "internal")))]
        let _ = (artifact_dir, artifacts);
        Ok(LoadedManifestCard {
            key: card_ref.to_string(),
            card_ref,
            card,
            aliases: entry.aliases.clone(),
            #[cfg(any(test, feature = "internal"))]
            artifacts,
            #[cfg(any(test, feature = "internal"))]
            artifact_dir,
        })
    }

    /// Validate durable, nested, and registration-only references in one Card spec.
    ///
    /// Validation precedence is fixed: unresolved paths, registration-only
    /// siblings, missing UIDs, then missing graph targets. Sibling detection is
    /// typed and includes nested inline Agent and Prompt bodies.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error describing the first reference
    /// violation in the prescribed precedence order.
    fn validate_spec_refs(card: &Card, known: &BTreeSet<String>) -> Result<(), WyrdError> {
        if let Some(path) = unresolved_card_ref_paths(&card.spec).first() {
            return Err(state_bundle_error(
                "hydrated Card contains an unresolved path reference",
                json!({ "card_ref": exact_card_ref_for_error(card), "path": path }),
            ));
        }
        if let Some(sibling) = registration_only_sibling_refs(&card.spec).first() {
            return Err(state_bundle_error(
                "hydrated Card contains a registration-only sibling reference",
                json!({
                    "owner": exact_card_ref_for_error(card),
                    "card_ref": sibling,
                    "reference_form": "sibling",
                }),
            ));
        }
        for card_ref in scope_child_card_refs(&card.spec) {
            if card_ref.uid.is_none() {
                return Err(state_bundle_error(
                    "hydrated Card reference is missing its required UID",
                    json!({ "card_ref": card_ref, "owner": exact_card_ref_for_error(card) }),
                ));
            }
            let key = card_ref.to_string();
            if !known.contains(&key) {
                return Err(state_bundle_error(
                    "hydrated Card spec reference is absent from the graph",
                    json!({ "card_ref": card_ref, "owner": exact_card_ref_for_error(card) }),
                ));
            }
        }
        Ok(())
    }

    /// Validate every server-derived outbound relationship against graph indexes.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when a relationship lacks a UID,
    /// points outside the graph, or disagrees with its alias projection.
    fn validate_relationships(
        card: &Card,
        aliases: &BTreeMap<String, String>,
        known: &BTreeSet<String>,
    ) -> Result<(), WyrdError> {
        let expected = wyrd_spec::graph::relationships_from_spec(&card.spec);
        if card.relationships.outbound != expected.outbound
            || card.relationships.outbound_refs != expected.outbound_refs
        {
            return Err(state_bundle_error(
                "hydrated relationship projection does not match its resolved Card spec",
                json!({ "owner": exact_card_ref_for_error(card) }),
            ));
        }
        for relationship in &card.relationships.outbound_refs {
            let card_ref = &relationship.card_ref;
            if card_ref.uid.is_none() {
                return Err(state_bundle_error(
                    "hydrated relationship is missing its required UID",
                    json!({ "owner": exact_card_ref_for_error(card), "card_ref": card_ref }),
                ));
            }
            let key = card_ref.to_string();
            if !known.contains(&key) {
                return Err(state_bundle_error(
                    "hydrated relationship target is absent from the graph",
                    json!({ "owner": exact_card_ref_for_error(card), "card_ref": card_ref }),
                ));
            }
            if let Some(alias) = &relationship.alias
                && aliases.get(alias) != Some(&key)
            {
                return Err(state_bundle_error(
                    "hydrated relationship alias does not resolve to its CardRef",
                    json!({ "owner": exact_card_ref_for_error(card), "alias": alias, "card_ref": card_ref }),
                ));
            }
        }
        Ok(())
    }

    /// Verify one artifact's confined path, size, digest, and metadata.
    ///
    /// # Errors
    ///
    /// Returns an unhydrated-artifact error when complete payload metadata is
    /// absent, or an invalid-state-bundle error when path, filesystem, size,
    /// or digest validation fails.
    fn validate_artifact(
        &self,
        entry: &BundleArtifactManifest,
    ) -> Result<HydratedArtifact, WyrdError> {
        validate_artifact_path(&entry.relative_path)?;
        let local_path = entry.local_path.as_deref().ok_or_else(|| {
            unhydrated_error(
                &self.root,
                "complete hydration is missing an artifact payload path",
            )
        })?;
        let payload = confined_existing_file(&self.root, local_path)?;
        let metadata = fs::metadata(&payload).map_err(|error| {
            state_bundle_error(
                "hydrated artifact payload cannot be read",
                json!({ "path": payload, "source": error.to_string() }),
            )
        })?;
        let expected_size = u64::try_from(entry.size_bytes).map_err(|_| {
            state_bundle_error(
                "hydrated artifact inventory has a negative size",
                json!({ "path": payload, "size_bytes": entry.size_bytes }),
            )
        })?;
        if metadata.len() != expected_size {
            return Err(state_bundle_error(
                "hydrated artifact payload size does not match its inventory",
                json!({ "path": payload, "expected_size": expected_size, "actual_size": metadata.len() }),
            ));
        }
        let digest = sha256_base64(&payload)?;
        if digest != entry.sha256 {
            return Err(state_bundle_error(
                "hydrated artifact payload digest does not match its inventory",
                json!({ "path": payload, "expected_sha256": entry.sha256, "actual_sha256": digest }),
            ));
        }
        Ok(HydratedArtifact {
            relative_path: entry.relative_path.clone(),
            local_path: payload,
            #[cfg(any(test, feature = "internal"))]
            sha256: entry.sha256.clone(),
            #[cfg(any(test, feature = "internal"))]
            size_bytes: expected_size,
            #[cfg(any(test, feature = "internal"))]
            content_type: entry.content_type.clone(),
        })
    }
}

/// Build a structured invalid-state-bundle error for local hydration failures.
///
/// The helper is stateless because its result depends only on the supplied
/// message and detail payload; the owning validation stage remains on
/// `WyrdState`.
fn state_bundle_error(message: impl Into<String>, details: Value) -> WyrdError {
    WyrdError::SdkInvalidStateBundle {
        message: message.into(),
        details,
    }
}

/// Construct native typed holders from the already validated Card envelope map.
///
/// This is the third immutable-state construction pass. It consumes envelope
/// clones because each native holder owns its declarative spec projection; it
/// never reads or copies artifact payload bytes. Conversion failures are
/// normalized here so callers receive the exact `CardRef` and kind that failed.
///
/// # Errors
/// Returns `WYRD_SDK_400_INVALID_STATE_BUNDLE` when a validated envelope cannot
/// be converted to its required native typed holder.
fn hydrate_typed_cards(cards: &BTreeMap<String, Arc<Card>>) -> Result<TypedCards, WyrdError> {
    let mut typed = TypedCards::default();
    for (key, envelope) in cards {
        match envelope.kind {
            CardKind::Agent => {
                let holder = AgentCard::from_envelope(Card::clone(envelope))
                    .map_err(|error| typed_hydration_error(envelope, &error))?;
                typed.agents.insert(key.clone(), holder);
            }
            CardKind::Prompt => {
                let holder = PromptCard::from_card(Card::clone(envelope))
                    .map_err(|error| typed_hydration_error(envelope, &error))?;
                typed.prompts.insert(key.clone(), holder);
            }
            CardKind::Model => {
                let holder = ModelCard::from_card(Card::clone(envelope))
                    .map_err(|error| typed_hydration_error(envelope, &error))?;
                typed.models.insert(key.clone(), holder);
            }
            CardKind::Data => {
                let holder = DataCard::from_card(Card::clone(envelope))
                    .map_err(|error| typed_hydration_error(envelope, &error))?;
                typed.data.insert(key.clone(), holder);
            }
            _ => {}
        }
    }
    typed.agent_prompts = typed
        .agents
        .iter()
        .filter_map(|(key, agent)| {
            Some((key.clone(), agent.spec.prompt.as_card_ref()?.to_string()))
        })
        .collect();
    for key in typed.agents.keys() {
        typed.agent(key)?;
    }
    Ok(typed)
}

/// Normalize one native holder conversion failure at the state boundary.
///
/// The bundle graph has already validated this envelope's identity, so the
/// error detail uses that identity directly and never introduces a second
/// fallible `CardRef` conversion path.
#[must_use]
fn typed_hydration_error(card: &Card, source: &WyrdError) -> WyrdError {
    WyrdError::SdkInvalidStateBundle {
        message: format!(
            "failed to construct typed {} Card from validated bundle envelope",
            card.kind.wire_name(),
        ),
        details: json!({
            "card_ref": exact_card_ref_for_error(card),
            "kind": card.kind.wire_name(),
            "reason": source.to_string(),
        }),
    }
}

/// Report a typed map omission after graph validation and holder construction.
///
/// # Panics
/// This helper never panics; it only constructs a stable invariant error.
#[must_use]
fn typed_map_invariant(alias: &str, key: &str, expected: &CardKind) -> WyrdError {
    state_bundle_error(
        "validated typed Card map is missing its exact CardRef entry",
        json!({
            "alias": alias,
            "card_ref_key": key,
            "expected_kind": expected.wire_name(),
        }),
    )
}

/// Validates exact root identity and persisted relationship projections.
impl BundleReader<'_> {
    /// Confirm that the manifest root is an exact, loaded Service Card.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when the root is absent, has a
    /// mismatched identity, or is not a Service Card.
    fn validate_root(root: &CardRef, loaded: &[LoadedManifestCard]) -> Result<(), WyrdError> {
        let Some(item) = loaded.iter().find(|item| item.key == root.to_string()) else {
            return Err(state_bundle_error(
                "Card bundle root is not present in its Card set",
                json!({ "root": root }),
            ));
        };
        if item.card_ref != *root || item.card.kind != CardKind::Service {
            return Err(state_bundle_error(
                "Card bundle root identity or kind does not match its manifest",
                json!({ "root": root, "actual": item.card_ref, "actual_kind": item.card.kind }),
            ));
        }
        Ok(())
    }

    /// Require the declared root to reach every Card published in its bundle.
    ///
    /// A hydrated state is one immutable Service graph, not a local Card cache.
    /// Walking canonical outbound relationships from the exact Service root
    /// rejects an otherwise individually valid orphan before the state becomes
    /// visible to callers.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state-bundle error when a published Card is not
    /// reachable from the declared root through canonical outbound references.
    fn validate_reachable_from_root(
        root: &CardRef,
        loaded: &[LoadedManifestCard],
    ) -> Result<(), WyrdError> {
        let cards = loaded
            .iter()
            .map(|item| (item.key.as_str(), &item.card))
            .collect::<BTreeMap<_, _>>();
        let mut pending = vec![root.to_string()];
        let mut reachable = BTreeSet::new();

        while let Some(key) = pending.pop() {
            if !reachable.insert(key.clone()) {
                continue;
            }
            let card = cards.get(key.as_str()).ok_or_else(|| {
                state_bundle_error(
                    "hydrated root traversal encountered a missing Card",
                    json!({ "card_ref_key": key }),
                )
            })?;
            pending.extend(
                card.relationships
                    .outbound_refs
                    .iter()
                    .map(|relationship| relationship.card_ref.to_string()),
            );
        }

        if reachable.len() != cards.len() {
            let unreachable = cards
                .keys()
                .filter(|key| !reachable.contains::<str>(*key))
                .copied()
                .collect::<Vec<_>>();
            return Err(state_bundle_error(
                "Card bundle contains Cards unreachable from its root",
                json!({ "root": root, "unreachable": unreachable }),
            ));
        }
        Ok(())
    }
}

/// Convert a hydrated Card envelope into its exact UID-bearing reference.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the Card lacks a pinned version
/// or required UID.
fn exact_card_ref(card: &Card, path: &Path) -> Result<CardRef, WyrdError> {
    let version = card.metadata.resolved_pin().cloned().ok_or_else(|| {
        state_bundle_error(
            "hydrated Card is missing an exact version pin",
            json!({ "path": path }),
        )
    })?;
    let uid = card.metadata.uid.clone().ok_or_else(|| {
        state_bundle_error(
            "hydrated Card is missing its required UID",
            json!({ "path": path }),
        )
    })?;
    Ok(CardRef {
        kind: card.kind.clone(),
        name: card.metadata.name.clone(),
        version,
        uid: Some(uid),
    })
}

/// Canonicalize and verify the root directory used for local hydration.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the path cannot be inspected,
/// is not a directory, or cannot be canonicalized.
fn absolute_bundle(bundle: &Path) -> Result<PathBuf, WyrdError> {
    let metadata = fs::symlink_metadata(bundle).map_err(|error| {
        state_bundle_error(
            "Card bundle directory cannot be read",
            json!({ "path": bundle, "source": error.to_string() }),
        )
    })?;
    if !metadata.is_dir() {
        return Err(state_bundle_error(
            "Card bundle path is not a directory",
            json!({ "path": bundle }),
        ));
    }
    fs::canonicalize(bundle).map_err(|error| {
        state_bundle_error(
            "Card bundle directory cannot be canonicalized",
            json!({ "path": bundle, "source": error.to_string() }),
        )
    })
}

/// Join one manifest-relative path to a bundle without permitting traversal.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the relative path is empty,
/// absolute, or contains parent/root/prefix components.
fn confined_path(root: &Path, relative: &str) -> Result<PathBuf, WyrdError> {
    if relative.is_empty() {
        return Err(state_bundle_error(
            "Card bundle path is empty",
            json!({ "path": relative }),
        ));
    }
    let path = Path::new(relative);
    if path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(state_bundle_error(
            "Card bundle path escapes its root",
            json!({ "path": relative, "root": root }),
        ));
    }
    Ok(root.join(path))
}

/// Resolve a manifest file and verify its canonical target stays in the bundle.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the path is missing, not a regular
/// file, cannot be canonicalized, or escapes the bundle through a symlink.
fn confined_existing_file(root: &Path, relative: &str) -> Result<PathBuf, WyrdError> {
    let root = absolute_bundle(root)?;
    let path = confined_path(&root, relative)?;
    let metadata = fs::symlink_metadata(&path).map_err(|error| {
        state_bundle_error(
            "Card bundle file cannot be read",
            json!({ "path": path, "source": error.to_string() }),
        )
    })?;
    if !metadata.is_file() {
        return Err(state_bundle_error(
            "Card bundle projection is not a regular file",
            json!({ "path": path }),
        ));
    }
    let canonical = fs::canonicalize(&path).map_err(|error| {
        state_bundle_error(
            "Card bundle file cannot be canonicalized",
            json!({ "path": path, "source": error.to_string() }),
        )
    })?;
    if !canonical.starts_with(&root) {
        return Err(state_bundle_error(
            "Card bundle path escapes its root",
            json!({ "path": path, "root": root }),
        ));
    }
    Ok(canonical)
}

/// Resolve an artifact directory and verify its canonical target stays in the bundle.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the path is missing, not a
/// directory, cannot be canonicalized, or escapes the bundle through a symlink.
fn confined_existing_dir(root: &Path, relative: &str) -> Result<PathBuf, WyrdError> {
    let root = absolute_bundle(root)?;
    let path = confined_path(&root, relative)?;
    let metadata = fs::symlink_metadata(&path).map_err(|error| {
        state_bundle_error(
            "hydrated artifact directory cannot be read",
            json!({ "path": path, "source": error.to_string() }),
        )
    })?;
    if !metadata.is_dir() {
        return Err(state_bundle_error(
            "hydrated artifact directory is not a directory",
            json!({ "path": path }),
        ));
    }
    let canonical = fs::canonicalize(&path).map_err(|error| {
        state_bundle_error(
            "hydrated artifact directory cannot be canonicalized",
            json!({ "path": path, "source": error.to_string() }),
        )
    })?;
    if !canonical.starts_with(&root) {
        return Err(state_bundle_error(
            "hydrated artifact directory escapes its root",
            json!({ "path": path, "root": root }),
        ));
    }
    Ok(canonical)
}

/// Validate the filename-safe alias syntax used by hydration projections.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the alias is empty, traversal-like,
/// contains a separator, or contains a character outside the safe ASCII set.
fn validate_alias(alias: &str) -> Result<(), WyrdError> {
    if alias.is_empty()
        || alias == "."
        || alias == ".."
        || alias.contains('/')
        || alias.contains('\\')
        || alias.bytes().any(
            |byte| !matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' | b'-'),
        )
    {
        return Err(state_bundle_error(
            "Card bundle contains an unsafe alias",
            json!({ "alias": alias }),
        ));
    }
    Ok(())
}

/// Validate the slash-delimited relative path recorded for one artifact.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the path is empty, absolute,
/// contains separators or traversal segments, or contains unsafe characters.
fn validate_artifact_path(path: &str) -> Result<(), WyrdError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.split('/').any(|segment| {
            segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.bytes().any(
                    |byte| !matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' | b'-'),
                )
        })
    {
        return Err(state_bundle_error(
            "artifact path is not confined to the Card bundle",
            json!({ "relative_path": path }),
        ));
    }
    Ok(())
}

/// Hash a verified local artifact payload using the bundle's digest encoding.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the payload cannot be opened or
/// read during streaming hashing.
fn sha256_base64(path: &Path) -> Result<String, WyrdError> {
    let mut file = File::open(path).map_err(|error| {
        state_bundle_error(
            "hydrated artifact cannot be opened",
            json!({ "path": path, "source": error.to_string() }),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 128 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            state_bundle_error(
                "hydrated artifact cannot be read",
                json!({ "path": path, "source": error.to_string() }),
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(hasher.finalize()))
}

/// Decode one hydrated YAML projection into its typed Rust contract.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the projection cannot be read or
/// does not deserialize as the requested type.
fn read_yaml<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, WyrdError> {
    let contents = fs::read(path).map_err(|error| {
        state_bundle_error(
            "Card bundle file cannot be read",
            json!({ "path": path, "source": error.to_string() }),
        )
    })?;
    serde_yaml::from_slice(&contents).map_err(|error| {
        state_bundle_error(
            "Card bundle YAML is invalid",
            json!({ "path": path, "source": error.to_string() }),
        )
    })
}

/// Return a UTF-8 manifest-relative path after confinement has been established.
///
/// # Errors
///
/// Returns an invalid-state-bundle error when the path is outside the bundle or
/// cannot be represented as UTF-8.
fn relative_path(root: &Path, path: &Path) -> Result<String, WyrdError> {
    path.strip_prefix(root)
        .map_err(|_| {
            state_bundle_error(
                "hydrated path is outside its bundle",
                json!({ "path": path, "root": root }),
            )
        })
        .and_then(|relative| {
            relative.to_str().map(str::to_owned).ok_or_else(|| {
                state_bundle_error("hydrated path is not valid UTF-8", json!({ "path": path }))
            })
        })
}

/// Project the already validated envelope identity into exact `CardRef`
/// details for a state error without introducing a second fallible conversion.
#[must_use]
fn exact_card_ref_for_error(card: &Card) -> Value {
    json!({ "kind": card.kind, "name": card.metadata.name, "version": card.metadata.version, "uid": card.metadata.uid })
}

/// Construct the stable error for a duplicate exact Card reference.
#[must_use]
fn invalid_duplicate_ref(card_ref: &CardRef) -> WyrdError {
    state_bundle_error(
        "Card bundle contains a duplicate CardRef",
        json!({ "card_ref": card_ref }),
    )
}

/// Construct the stable error for two Cards claiming one alias.
#[must_use]
fn conflicting_alias(alias: &str, existing: &str, incoming: &str) -> WyrdError {
    state_bundle_error(
        "Card bundle contains a conflicting alias",
        json!({ "alias": alias, "existing_card_ref_key": existing, "incoming_card_ref_key": incoming }),
    )
}

/// Construct the stable error for a metadata-only or incomplete bundle.
#[must_use]
fn unhydrated_error(path: &Path, message: &str) -> WyrdError {
    WyrdError::SdkUnhydratedArtifact {
        message: message.to_owned(),
        details: json!({ "path": path }),
    }
}

/// One Card from a Card bundle manifest after its envelope, identity,
/// aliases, and artifacts have been validated against disk.
///
/// Produced per manifest entry while loading a local bundle and then indexed
/// by `key` to build the in-memory Card graph; construction guarantees the
/// Card carries a UID and that every artifact lies inside `artifact_dir`.
#[derive(Debug)]
struct LoadedManifestCard {
    /// Canonical exact-reference key used by every graph index.
    key: String,
    /// Exact identity read from the Card envelope and manifest.
    card_ref: CardRef,
    /// Complete Card envelope loaded from disk.
    card: Card,
    /// Manifest aliases validated against their projection files.
    aliases: Vec<String>,
    /// Verified artifacts owned by this Card.
    #[cfg(any(test, feature = "internal"))]
    artifacts: Vec<HydratedArtifact>,
    /// Canonical artifact directory when the Card has artifacts.
    #[cfg(any(test, feature = "internal"))]
    artifact_dir: Option<PathBuf>,
}

/// On-disk alias projection read from `aliases/<alias>.yaml` in a hydrated
/// bundle.
///
/// Bundle loading rejects the bundle unless every field matches the manifest
/// entry that declares the alias; unknown fields are refused so a tampered or
/// newer-format projection fails closed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AliasRecord {
    /// Alias represented by this projection filename.
    alias: String,
    /// Exact Card reference addressed by the alias.
    card_ref: CardRef,
    /// Relative Card projection path paired with the alias.
    card_path: String,
}

/// How a state's runtime-managed OpenTelemetry tracer provider failed to flush.
///
/// Python and TypeScript state flush and shutdown first flush the provider
/// their managed telemetry setup installed, then always attempt the native Bifrost
/// drain. This value carries the provider stage's outcome across that drain so
/// both runtimes report the same catalog error: OTEL is primary and the
/// drain's stable code, when it also failed, is secondary detail. `cause` is a
/// payload-free stage description such as an exception type name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryFlushFailure {
    /// Whether the provider reported its configured export bound expired.
    timed_out: bool,
    /// Payload-free description of the failure, never an exception message.
    cause: String,
}

impl TelemetryFlushFailure {
    /// A provider flush that did not finish within its configured bound.
    pub fn timeout(cause: impl Into<String>) -> Self {
        Self {
            timed_out: true,
            cause: cause.into(),
        }
    }

    /// A provider flush that raised or rejected for any other reason.
    pub fn failed(cause: impl Into<String>) -> Self {
        Self {
            timed_out: false,
            cause: cause.into(),
        }
    }

    /// Build the catalog error, recording `native_code` from a failed drain.
    ///
    /// Produces `WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT` or
    /// `WYRD_SDK_503_TELEMETRY_FLUSH_FAILED` with `details.stage`,
    /// `details.cause`, and `details.native_code` (null when the drain passed).
    pub fn into_error(self, native_code: Option<&str>) -> WyrdError {
        let details = json!({
            "stage": "opentelemetry",
            "cause": self.cause,
            "native_code": native_code,
        });
        if self.timed_out {
            WyrdError::SdkTelemetryFlushTimeout {
                message: format!(
                    "the managed OpenTelemetry provider did not flush completed spans within its export timeout ({})",
                    self.cause
                ),
                details,
            }
        } else {
            WyrdError::SdkTelemetryFlushFailed {
                message: format!(
                    "the managed OpenTelemetry provider failed to flush completed spans ({})",
                    self.cause
                ),
                details,
            }
        }
    }

    /// Combine an optional provider failure with the native drain's result.
    ///
    /// # Errors
    /// Returns the telemetry error carrying the drain's code when the provider
    /// failed, otherwise the drain's own error unchanged.
    pub fn settle(telemetry: Option<Self>, native: Result<(), WyrdError>) -> Result<(), WyrdError> {
        match (telemetry, native) {
            (None, native) => native,
            (Some(failure), native) => {
                Err(failure.into_error(native.as_ref().err().map(WyrdError::code)))
            }
        }
    }
}

#[cfg(test)]
/// Exercises local Card bundle loading, typed Card projections, reference
/// closure, alias identity, and artifact confinement without network access.
pub(crate) mod tests {
    use super::{ConfigureOptions, DEPLOYMENT_ENVIRONMENT_VAR};
    use crate::WyrdClient;
    use crate::environment::Environment;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use base64::Engine;
    use serde::Serialize;
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use skald_spec::{OpenAiChatRequest, Prompt, ProviderRequest};
    use tempfile::{TempDir, tempdir};
    use wyrd_semver::{VersionBlock, VersionSpec};
    use wyrd_spec::api_version::ApiVersion;
    use wyrd_spec::card::agent::{AgentRunConfigSpec, AgentSpec};
    use wyrd_spec::card::data::{CustomDataMeta, DataInterface, DataSchema, DataSpec, DataStats};
    use wyrd_spec::card::field::FieldSpec;
    use wyrd_spec::card::model::{CustomMeta, ModelInterface, ModelSignature, ModelSpec, TaskType};
    use wyrd_spec::card::prompt::PromptSpec;
    use wyrd_spec::card::service::{ServiceComponent, ServiceSpec, ServiceTable};
    use wyrd_spec::card::trigger::{TriggerActivation, TriggerSpec};
    use wyrd_spec::card::verifier::{
        AgentCall, Check, Requirement, VerificationBinding, VerifierSpec,
    };
    use wyrd_spec::envelope::{Card, CardKind, Metadata, Relationships, Spec};
    use wyrd_spec::graph::relationships_from_spec;
    use wyrd_spec::ids::{CardName, CardUid};
    use wyrd_spec::reference::{CardRef, InlineableRef, Ref};
    use wyrd_spec::registry::{
        BundleArtifactManifest, BundleCardManifest, BundleManifest, BundleMode,
    };

    use super::{HydratedArtifact, HydratedCard, WyrdState};
    use wyrd_spec::error::WyrdError;

    /// Deterministic payload metadata used to materialize a hydrated artifact
    /// in a temporary bundle fixture.
    #[derive(Clone)]
    struct TestArtifact {
        /// Bundle-relative payload path recorded in the artifact manifest.
        relative_path: String,
        /// Exact bytes written to the fixture payload and hashed in its manifest.
        bytes: Vec<u8>,
        /// Optional content type copied into the hydrated artifact manifest.
        content_type: Option<String>,
    }

    /// Owns a complete temporary Card bundle and the in-memory values used
    /// to rewrite projections while testing validation failures.
    pub(crate) struct TestBundle {
        /// Temporary directory containing metadata, Card projections, aliases,
        /// and verified artifact payloads.
        root: TempDir,
        /// Mutable Card bundle manifest serialized by [`Self::write`].
        manifest: BundleManifest,
        /// Card envelopes keyed by their exact canonical `CardRef` string.
        cards: RefCell<BTreeMap<String, Card>>,
        /// Artifact bytes keyed by exact `CardRef` and relative payload path.
        artifact_bytes: RefCell<BTreeMap<(String, String), Vec<u8>>>,
    }

    impl TestBundle {
        /// Build the smallest complete Service graph used by validation tests.
        ///
        /// # Panics
        /// Panics if the temporary directory cannot be created or fixture
        /// values cannot be serialized and written.
        pub(crate) fn complete_service() -> Self {
            Self::complete_service_with_tables(&[])
        }

        /// [`Self::complete_service`] whose root Service declares `tables`,
        /// each with an empty object schema.
        ///
        /// # Panics
        /// Panics if the temporary directory cannot be created or a Card,
        /// the manifest, or a fixture file cannot be serialized and written.
        pub(crate) fn complete_service_with_tables(tables: &[&str]) -> Self {
            let root_ref = test_ref(CardKind::Service, "service", 1);
            let model_ref = test_ref(CardKind::Model, "model", 2);
            let backup_ref = test_ref(CardKind::Model, "backup", 3);
            let service_spec = ServiceSpec {
                components: vec![
                    ServiceComponent {
                        alias: "model".to_owned(),
                        card_ref: Ref::Ref(model_ref.clone()),
                        verified_by: Vec::new(),
                        source: None,
                        config: BTreeMap::new(),
                        credential_refs: Vec::new(),
                    },
                    ServiceComponent {
                        alias: "backup".to_owned(),
                        card_ref: Ref::Ref(backup_ref.clone()),
                        verified_by: Vec::new(),
                        source: None,
                        config: BTreeMap::new(),
                        credential_refs: Vec::new(),
                    },
                ],
                tables: tables
                    .iter()
                    .map(|name| ServiceTable {
                        name: (*name).to_owned(),
                        schema: serde_json::json!({ "type": "object" }),
                    })
                    .collect(),
                ..ServiceSpec::default()
            };
            let mut bundle = Self {
                root: tempdir().expect("test bundle tempdir is available"),
                manifest: BundleManifest {
                    api_version: "wyrd/bundle/v1".to_owned(),
                    mode: BundleMode::Complete,
                    root: root_ref.clone(),
                    cards: Vec::new(),
                    card_count: 0,
                    artifact_count: 0,
                    downloaded_artifact_count: 0,
                },
                cards: RefCell::new(BTreeMap::new()),
                artifact_bytes: RefCell::new(BTreeMap::new()),
            };
            bundle.add_card(
                "root",
                card(
                    &root_ref,
                    CardKind::Service,
                    Spec::Service(service_spec.clone()),
                    relationships_from_spec(&Spec::Service(service_spec)),
                ),
                &[],
            );
            bundle.add_card(
                "model",
                card(
                    &model_ref,
                    CardKind::Model,
                    Spec::Model(model_spec()),
                    Relationships::default(),
                ),
                &[],
            );
            bundle.add_card(
                "backup",
                card(
                    &backup_ref,
                    CardKind::Model,
                    Spec::Model(model_spec()),
                    Relationships::default(),
                ),
                &[],
            );
            bundle.manifest.card_count = bundle.manifest.cards.len();
            bundle.manifest.artifact_count = 0;
            bundle.manifest.downloaded_artifact_count = 0;
            bundle.write();
            bundle
        }

        /// Add one deterministic Model artifact to the complete Service graph.
        ///
        /// # Panics
        /// Panics if the model entry is absent, fixture sizes cannot convert,
        /// or the updated bundle cannot be written.
        fn with_artifact() -> Self {
            let mut bundle = Self::complete_service();
            let model_ref = test_ref(CardKind::Model, "model", 2);
            let artifact = TestArtifact {
                relative_path: "weights.bin".to_owned(),
                bytes: b"weights".to_vec(),
                content_type: Some("application/octet-stream".to_owned()),
            };
            let entry = bundle
                .manifest
                .cards
                .iter_mut()
                .find(|entry| entry.card_ref == model_ref)
                .expect("model fixture exists");
            bundle.artifact_bytes.borrow_mut().insert(
                (model_ref.to_string(), artifact.relative_path.clone()),
                artifact.bytes.clone(),
            );
            entry.artifacts.push(BundleArtifactManifest {
                relative_path: artifact.relative_path.clone(),
                sha256: digest(&artifact.bytes),
                size_bytes: i64::try_from(artifact.bytes.len()).expect("fixture size fits"),
                content_type: artifact.content_type,
                local_path: Some("cards/model/artifacts/weights.bin".to_owned()),
            });
            bundle.manifest.card_count = bundle.manifest.cards.len();
            bundle.manifest.artifact_count = 1;
            bundle.manifest.downloaded_artifact_count = 1;
            bundle.write();
            bundle
        }

        /// Build a graph containing every typed SDK projection and two prompt
        /// forms while keeping artifact bytes outside the holder values.
        ///
        /// # Panics
        /// Panics if fixture construction or serialization fails.
        pub(crate) fn with_typed_cards() -> Self {
            let mut bundle = Self::complete_service();
            let prompt_ref = test_ref(CardKind::Prompt, "triage", 4);
            let agent_ref = test_ref(CardKind::Agent, "triage", 6);
            let data_ref = test_ref(CardKind::Data, "training", 7);
            let check_ref = test_ref(CardKind::Verifier, "quality", 8);
            let drift_ref = test_ref(CardKind::Verifier, "model-drift", 9);

            bundle.add_card(
                "triage_prompt",
                card(
                    &prompt_ref,
                    CardKind::Prompt,
                    Spec::Prompt(prompt_spec("triage")),
                    Relationships::default(),
                ),
                &[],
            );
            bundle.add_card(
                "agent_triage",
                canonical_card(
                    &agent_ref,
                    CardKind::Agent,
                    registered_agent_spec(&prompt_ref),
                ),
                &[],
            );
            bundle.add_card(
                "training_data",
                card(
                    &data_ref,
                    CardKind::Data,
                    Spec::Data(data_spec()),
                    Relationships::default(),
                ),
                &[],
            );
            bundle.add_card(
                "quality_check",
                card(
                    &check_ref,
                    CardKind::Verifier,
                    Spec::Verifier(assert_verifier()),
                    Relationships::default(),
                ),
                &[],
            );
            bundle.add_card(
                "model_drift",
                card(
                    &drift_ref,
                    CardKind::Verifier,
                    Spec::Verifier(drift_verifier()),
                    Relationships::default(),
                ),
                &[],
            );
            let root_ref = test_ref(CardKind::Service, "service", 1);
            bundle.rewrite_card(&root_ref, |card| {
                let Spec::Service(spec) = &mut card.spec else {
                    panic!("fixture root is a Service");
                };
                spec.components.extend([
                    service_component("triage_prompt", &prompt_ref),
                    service_component("training_data", &data_ref),
                    service_component("agent_triage", &agent_ref),
                ]);
                spec.verified_by.extend([
                    verification_binding(check_ref, None),
                    verification_binding(
                        drift_ref,
                        Some(TriggerActivation::Schedule {
                            cron: "0 * * * *".to_owned(),
                            tz: None,
                        }),
                    ),
                ]);
            });
            bundle.write();
            bundle
        }

        /// Build [`Self::with_typed_cards`] with Verifiers bound at every
        /// level: `judge` 1.0.0 on the `model` component, a second `model`
        /// occurrence binding `judge` 2.0.0 then `solo`, `judge` 2.0.0 on the
        /// `agent_triage` component, and `judge` 1.0.0 then `solo` on the
        /// triage Agent itself. Returns the bundle and `judge` 1.0.0, `judge`
        /// 2.0.0, and `solo`.
        ///
        /// # Panics
        /// Panics if fixture construction or serialization fails.
        pub(crate) fn with_bound_verifiers() -> (Self, [CardRef; 3]) {
            let mut bundle = Self::with_typed_cards();
            let judge = test_ref(CardKind::Verifier, "judge", 0x20);
            let judge_next = CardRef {
                version: VersionBlock::parse("2.0.0").expect("fixture version is valid"),
                uid: test_ref(CardKind::Verifier, "judge", 0x21).uid,
                ..judge.clone()
            };
            let solo = test_ref(CardKind::Verifier, "solo", 0x22);
            for (alias, verifier) in [
                ("judge", &judge),
                ("judge_next", &judge_next),
                ("solo", &solo),
            ] {
                bundle.add_card(
                    alias,
                    card(
                        verifier,
                        CardKind::Verifier,
                        Spec::Verifier(assert_verifier()),
                        Relationships::default(),
                    ),
                    &[],
                );
            }
            let model_ref = test_ref(CardKind::Model, "model", 2);
            let agent_ref = test_ref(CardKind::Agent, "triage", 6);
            bundle.add_alias("model_again", &model_ref);
            let bind = |refs: &[&CardRef]| -> Vec<VerificationBinding> {
                refs.iter()
                    .map(|verifier| verification_binding((*verifier).clone(), None))
                    .collect()
            };
            bundle.rewrite_card(&test_ref(CardKind::Service, "service", 1), |card| {
                let Spec::Service(spec) = &mut card.spec else {
                    panic!("fixture root is a Service");
                };
                for component in &mut spec.components {
                    match component.alias.as_str() {
                        "model" => component.verified_by = bind(&[&judge]),
                        "agent_triage" => component.verified_by = bind(&[&judge_next]),
                        _ => {}
                    }
                }
                let mut again = service_component("model_again", &model_ref);
                again.verified_by = bind(&[&judge_next, &solo]);
                spec.components.push(again);
            });
            bundle.rewrite_card(&agent_ref, |card| {
                let Spec::Agent(spec) = &mut card.spec else {
                    panic!("fixture triage Card is an Agent");
                };
                spec.verified_by = bind(&[&judge, &solo]);
            });
            bundle.write();
            (bundle, [judge, judge_next, solo])
        }

        /// Add a Verifier, bound to the root Service, whose agent check runs
        /// an inline Agent with a prompt in the supplied reference form.
        ///
        /// # Panics
        /// Panics if the agent-check fixture cannot be built, rewritten, or
        /// serialized.
        fn with_nested_prompt(&mut self, prompt_ref: CardRef, sibling: bool) -> CardRef {
            use wyrd_spec::verification::TaskId;

            let verifier_ref = test_ref(CardKind::Verifier, "judge", 4);
            let check = Check::Agent(
                AgentCall {
                    agent: InlineableRef::Inline(Box::new(AgentSpec {
                        prompt: if sibling {
                            InlineableRef::Sibling {
                                sibling: (&prompt_ref).into(),
                            }
                        } else {
                            InlineableRef::Ref(prompt_ref)
                        },
                        execution_route: wyrd_spec::ExecutionRoute::Native {},
                        tool_names: Vec::new(),
                        tool_sources: Vec::new(),
                        run_config: AgentRunConfigSpec::default(),
                        verified_by: Vec::new(),
                    })),
                    inputs: BTreeMap::new(),
                    workspace: BTreeMap::new(),
                }
                .into(),
            );
            let verifier = VerifierSpec {
                requirements: vec![Requirement {
                    id: TaskId::new("judge").expect("fixture requirement id is valid"),
                    statement: "The answer follows the policy.".to_owned(),
                    check,
                }],
                ..assert_verifier()
            };
            self.add_card(
                "judge",
                canonical_card(&verifier_ref, CardKind::Verifier, Spec::Verifier(verifier)),
                &[],
            );
            let root_ref = test_ref(CardKind::Service, "service", 1);
            self.rewrite_card(&root_ref, |card| {
                if let Spec::Service(spec) = &mut card.spec {
                    spec.verified_by
                        .push(verification_binding(verifier_ref.clone(), None));
                }
            });
            self.write();
            verifier_ref
        }

        /// Add a Card, aliases, manifest projections, and optional payloads.
        ///
        /// # Panics
        /// Panics if artifact sizes cannot convert to the manifest type.
        fn add_card(&mut self, alias: &str, card: Card, artifacts: &[TestArtifact]) -> CardRef {
            let card_ref = card_ref_from_card(&card);
            let key = card_ref.to_string();
            self.cards.borrow_mut().insert(key.clone(), card);
            let entries = artifacts
                .iter()
                .map(|artifact| {
                    self.artifact_bytes.borrow_mut().insert(
                        (key.clone(), artifact.relative_path.clone()),
                        artifact.bytes.clone(),
                    );
                    BundleArtifactManifest {
                        relative_path: artifact.relative_path.clone(),
                        sha256: digest(&artifact.bytes),
                        size_bytes: i64::try_from(artifact.bytes.len()).expect("fixture size fits"),
                        content_type: artifact.content_type.clone(),
                        local_path: Some(format!(
                            "cards/{alias}/artifacts/{}",
                            artifact.relative_path
                        )),
                    }
                })
                .collect::<Vec<_>>();
            self.manifest.cards.push(BundleCardManifest {
                aliases: vec![alias.to_owned()],
                card_ref: card_ref.clone(),
                card_path: format!("cards/{alias}/card.yaml"),
                relationships_path: format!("cards/{alias}/relationships.yaml"),
                artifact_inventory_path: format!("cards/{alias}/artifacts.yaml"),
                artifacts: entries,
            });
            card_ref
        }

        /// Add another persisted alias for an existing exact `CardRef`.
        ///
        /// # Panics
        /// Panics if the target Card is absent from the fixture manifest.
        fn add_alias(&mut self, alias: &str, target: &CardRef) {
            let entry = self
                .manifest
                .cards
                .iter_mut()
                .find(|entry| entry.card_ref == *target)
                .expect("fixture target exists");
            entry.aliases.push(alias.to_owned());
        }

        /// Materialize all fixture projections, payloads, aliases, and metadata.
        ///
        /// # Panics
        /// Panics if any fixture value is missing or filesystem/YAML writing fails.
        fn write(&self) {
            fs::create_dir_all(self.root.path().join("aliases"))
                .expect("fixture aliases dir writes");
            for entry in &self.manifest.cards {
                let card = self
                    .cards
                    .borrow()
                    .get(&entry.card_ref.to_string())
                    .cloned()
                    .expect("fixture Card exists");
                write_yaml(&self.root.path().join(&entry.card_path), &card);
                write_yaml(
                    &self.root.path().join(&entry.relationships_path),
                    &card.relationships,
                );
                write_yaml(
                    &self.root.path().join(&entry.artifact_inventory_path),
                    &entry.artifacts,
                );
                for artifact in &entry.artifacts {
                    let bytes = self
                        .artifact_bytes
                        .borrow()
                        .get(&(entry.card_ref.to_string(), artifact.relative_path.clone()))
                        .cloned()
                        .expect("fixture artifact bytes exist");
                    let path = self.root.path().join(
                        artifact
                            .local_path
                            .as_ref()
                            .expect("complete fixture artifact path"),
                    );
                    fs::create_dir_all(path.parent().expect("fixture artifact parent writes"))
                        .expect("fixture artifact parent exists");
                    fs::write(path, bytes).expect("fixture artifact writes");
                }
                for alias in &entry.aliases {
                    write_yaml(
                        &self
                            .root
                            .path()
                            .join("aliases")
                            .join(format!("{alias}.yaml")),
                        &serde_json::json!({ "alias": alias, "card_ref": entry.card_ref, "card_path": entry.card_path }),
                    );
                }
            }
            let mut manifest = self.manifest.clone();
            manifest.card_count = manifest.cards.len();
            manifest.artifact_count = manifest
                .cards
                .iter()
                .map(|entry| entry.artifacts.len())
                .sum();
            manifest.downloaded_artifact_count = manifest.artifact_count;
            write_yaml(&self.root.path().join("metadata.yaml"), &manifest);
        }

        /// Return the temporary bundle root used by `WyrdState::from_path`.
        pub(crate) fn path(&self) -> &Path {
            self.root.path()
        }

        /// Mutate and persist the manifest and each affected artifact inventory.
        ///
        /// # Panics
        /// Panics if updated projections cannot be serialized or written.
        fn rewrite_manifest(&mut self, f: impl FnOnce(&mut BundleManifest)) {
            f(&mut self.manifest);
            write_yaml(&self.root.path().join("metadata.yaml"), &self.manifest);
            for entry in &self.manifest.cards {
                write_yaml(
                    &self.root.path().join(&entry.artifact_inventory_path),
                    &entry.artifacts,
                );
            }
        }

        /// Mutate and persist one Card projection while retaining fixture state.
        ///
        /// # Panics
        /// Panics if the Card or manifest entry is absent or serialization fails.
        fn rewrite_card(&self, card_ref: &CardRef, f: impl FnOnce(&mut Card)) {
            let mut cards = self.cards.borrow_mut();
            let card = cards
                .get_mut(&card_ref.to_string())
                .expect("fixture Card exists");
            f(card);
            card.relationships = relationships_from_spec(&card.spec);
            let entry = self
                .manifest
                .cards
                .iter()
                .find(|entry| entry.card_ref == *card_ref)
                .expect("fixture manifest Card exists");
            write_yaml(&self.root.path().join(&entry.card_path), card);
            write_yaml(
                &self.root.path().join(&entry.relationships_path),
                &card.relationships,
            );
        }

        /// Replace one local artifact payload without changing its manifest digest.
        ///
        /// # Panics
        /// Panics if the Card, artifact entry, or local path is absent, or writing fails.
        fn rewrite_artifact(&self, card_ref: &CardRef, relative: &str, bytes: &[u8]) {
            let entry = self
                .manifest
                .cards
                .iter()
                .find(|entry| entry.card_ref == *card_ref)
                .expect("fixture artifact Card exists");
            let artifact = entry
                .artifacts
                .iter()
                .find(|artifact| artifact.relative_path == relative)
                .expect("fixture artifact exists");
            fs::write(
                self.root
                    .path()
                    .join(artifact.local_path.as_ref().expect("fixture artifact path")),
                bytes,
            )
            .expect("fixture artifact rewrite");
        }
    }

    /// The verified artifact inventory the state indexed for `alias`.
    ///
    /// # Panics
    /// Panics when the alias is unknown or has no indexed inventory.
    fn artifacts<'s>(state: &'s WyrdState, alias: &str) -> &'s [HydratedArtifact] {
        let key = state.index.resolve_key(alias).expect("alias resolves");
        state
            .index
            .artifacts_by_key(key)
            .expect("artifacts resolve")
    }

    /// Build a complete Card envelope with identity copied from `card_ref`.
    ///
    /// # Panics
    /// This pure constructor does not panic itself; invalid fixture identities
    /// are rejected by callers when constructing the input `CardRef`.
    fn card(card_ref: &CardRef, kind: CardKind, spec: Spec, relationships: Relationships) -> Card {
        Card {
            api_version: ApiVersion::v1(),
            kind,
            metadata: Metadata {
                name: card_ref.name.clone(),
                version: Some(VersionSpec::Pin(card_ref.version.clone())),
                bump: None,
                uid: card_ref.uid.clone(),
                labels: wyrd_spec::metadata::Labels::default(),
                annotations: wyrd_spec::metadata::Annotations::default(),
                spec_hash: None,
                artifact_hash: None,
                origin: None,
            },
            spec,
            relationships,
            status: None,
        }
    }

    /// Build a fixture Card with the canonical relationship projection derived
    /// from its resolved spec.
    fn canonical_card(card_ref: &CardRef, kind: CardKind, spec: Spec) -> Card {
        let relationships = relationships_from_spec(&spec);
        card(card_ref, kind, spec, relationships)
    }

    /// Build one runtime-owned Service component for a resolved fixture Card.
    fn service_component(alias: &str, card_ref: &CardRef) -> ServiceComponent {
        ServiceComponent {
            alias: alias.to_owned(),
            card_ref: Ref::Ref(card_ref.clone()),
            verified_by: Vec::new(),
            source: None,
            config: BTreeMap::new(),
            credential_refs: Vec::new(),
        }
    }

    /// Build a valid custom Model spec for typed-holder fixtures.
    ///
    /// # Panics
    /// Panics if fixture field names violate identifier grammar.
    fn model_spec() -> ModelSpec {
        ModelSpec {
            interface: ModelInterface::Custom(CustomMeta {
                framework_version: "1".to_owned(),
                model_subtype: None,
                loader_module: "fixture".to_owned(),
                loader_class: "Model".to_owned(),
                extra: BTreeMap::new(),
            }),
            task_type: TaskType::Other,
            signature: ModelSignature::new(
                vec![FieldSpec::new(
                    wyrd_spec::ids::ColumnName::new("input").expect("fixture field is valid"),
                    "float64",
                )],
                vec![FieldSpec::new(
                    wyrd_spec::ids::ColumnName::new("output").expect("fixture field is valid"),
                    "float64",
                )],
            ),
            sample_input: None,
            card_refs: Vec::new(),
        }
    }

    /// Project the exact pinned identity from a fixture Card envelope.
    ///
    /// # Panics
    /// Panics if fixture metadata has no pinned version.
    fn card_ref_from_card(card: &Card) -> CardRef {
        CardRef {
            kind: card.kind.clone(),
            name: card.metadata.name.clone(),
            version: card
                .metadata
                .resolved_pin()
                .cloned()
                .expect("fixture version is pinned"),
            uid: card.metadata.uid.clone(),
        }
    }

    /// Build a minimal valid native prompt for typed-state fixtures.
    ///
    /// # Panics
    /// Panics if the fixture chat request or prompt violates Skald validation.
    fn prompt(text: &str) -> skald_spec::Prompt {
        let request: OpenAiChatRequest = serde_json::from_value(serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": text }]
        }))
        .expect("fixture chat request is valid");
        Prompt::new(
            ProviderRequest::OpenAiChatCompletion(request),
            "fixture-model",
        )
        .expect("fixture prompt is valid")
    }

    /// Build a valid Prompt Card spec for the typed-state fixture.
    ///
    /// # Panics
    /// Panics if the generated prompt fails `PromptSpec` validation.
    fn prompt_spec(text: &str) -> PromptSpec {
        PromptSpec::new(prompt(text)).expect("fixture prompt spec is valid")
    }

    /// Build an Agent spec that resolves its prompt through the fixture graph.
    fn registered_agent_spec(prompt_ref: &CardRef) -> Spec {
        Spec::Agent(AgentSpec {
            prompt: InlineableRef::Ref(prompt_ref.clone()),
            execution_route: wyrd_spec::ExecutionRoute::Native {},
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec::default(),
            verified_by: Vec::new(),
        })
    }

    /// Build a valid custom Data Card spec without embedding artifact bytes.
    ///
    /// # Panics
    /// This pure constructor does not panic; validation occurs when its Card is loaded.
    fn data_spec() -> DataSpec {
        DataSpec {
            interface: DataInterface::Custom(CustomDataMeta {
                loader_module: "fixture".to_owned(),
                loader_class: "Data".to_owned(),
                extra: BTreeMap::new(),
            }),
            schema: DataSchema::empty(),
            card_refs: Vec::new(),
            splits: std::collections::HashMap::new(),
            target_columns: Vec::new(),
            sql: None,
            stats: DataStats {
                row_count: None,
                col_count: None,
                byte_count: 0,
                sha256: "0".repeat(64),
            },
        }
    }

    /// Build a one-requirement assert Verifier used to prove pure-spec
    /// borrowing.
    ///
    /// # Panics
    /// Panics if the static fixture stops decoding as a Verifier spec.
    fn assert_verifier() -> VerifierSpec {
        serde_json::from_value(serde_json::json!({
            "inputs": {"answer": {"type": "json"}},
            "requirements": [{
                "id": "answered",
                "statement": "The agent produced an answer.",
                "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"},
            }],
        }))
        .expect("static assert Verifier decodes")
    }

    /// Build a deterministic Custom metric drift Verifier for typed-state
    /// projection tests.
    ///
    /// # Panics
    /// Panics if the static fixture stops decoding as a Verifier spec.
    fn drift_verifier() -> VerifierSpec {
        serde_json::from_value(serde_json::json!({
            "description": "fixture drift",
            "inputs": {"current": {"type": "samples", "features": ["score"]}},
            "requirements": [{
                "id": "score-stable",
                "statement": "The score stays near its baseline.",
                "check": {
                    "kind": "drift",
                    "on": "inputs.current",
                    "method": "Custom",
                    "signal": {"kind": "Metric", "name": "score"},
                    "condition": {"kind": "Statistical"},
                    "profile": {
                        "kind": "Custom",
                        "metric_name": "score",
                        "baseline_value": 0.5,
                        "alert_threshold": 0.1,
                    },
                },
            }],
        }))
        .expect("static drift Verifier decodes")
    }

    /// Build a binding that attaches `verifier`, with an inline Trigger
    /// activation when one is given and explicit-only otherwise.
    ///
    /// # Panics
    /// This pure constructor does not panic.
    fn verification_binding(
        verifier: CardRef,
        activation: Option<TriggerActivation>,
    ) -> VerificationBinding {
        VerificationBinding {
            verifier: Ref::Ref(verifier),
            runs_on: activation.map(|activation| {
                InlineableRef::Inline(Box::new(TriggerSpec {
                    description: None,
                    activation,
                }))
            }),
            on_failure: Vec::new(),
            on_verdict_change: Vec::new(),
        }
    }

    /// Build a deterministic UID-bearing exact `CardRef` for fixture identities.
    ///
    /// # Panics
    /// Panics if generated identifiers violate their grammar.
    fn test_ref(kind: CardKind, name: &str, uid_suffix: u8) -> CardRef {
        let uid = format!("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b{uid_suffix:02x}");
        CardRef {
            kind,
            name: CardName::new(name).expect("fixture name is valid"),
            version: VersionBlock::parse("1.0.0").expect("fixture version is valid"),
            uid: Some(CardUid::new(uid).expect("fixture UID is valid")),
        }
    }

    /// Compute the base64-encoded SHA-256 digest stored in artifact manifests.
    fn digest(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes))
    }

    /// Serialize a fixture projection as YAML, creating its parent directory.
    ///
    /// # Panics
    /// Panics if the path has no parent, serialization fails, or filesystem I/O fails.
    fn write_yaml<T: Serialize>(path: &Path, value: &T) {
        fs::create_dir_all(path.parent().expect("fixture YAML path has parent"))
            .expect("fixture YAML parent exists");
        fs::write(
            path,
            serde_yaml::to_string(value).expect("fixture YAML serializes"),
        )
        .expect("fixture YAML writes");
    }

    /// Extract the structured details object from a public Wyrd error.
    fn problem_details(error: &WyrdError) -> Value {
        error.as_problem_json()["details"].clone()
    }

    /// Assert a state-construction failure has the expected stable code/detail.
    ///
    /// # Panics
    /// Panics if construction succeeds, the code differs, or the detail field is absent.
    fn assert_error(result: Result<WyrdState, WyrdError>, code: &str, field: &str) {
        let error = result.expect_err("bundle fixture must be rejected");
        assert_eq!(error.code(), code);
        assert!(
            !problem_details(&error)[field].is_null(),
            "missing detail field {field}: {}",
            problem_details(&error)
        );
    }

    /// Assert that a rejected bundle's recovery prescribes a complete pull into
    /// an explicit directory, never the envelope-only `get`.
    ///
    /// # Panics
    /// Panics if the bundle loads or the remediation names another recovery.
    fn assert_pull_recovery(result: Result<WyrdState, WyrdError>) {
        let error = result.expect_err("bundle fixture must be rejected");
        let remediation = error.remediation();
        assert!(
            remediation.contains("wyrd pull")
                && remediation.contains("--output-dir")
                && !remediation.contains("wyrd get"),
            "{remediation}"
        );
    }

    /// Assert the stable error shape used when durable state contains a sibling.
    ///
    /// # Panics
    ///
    /// Panics when `result` succeeds or its error lacks the invalid-bundle
    /// code, the owner, or the sibling projection of `expected_ref`.
    fn assert_sibling_error(result: Result<WyrdState, WyrdError>, expected_ref: &CardRef) {
        let error = result.expect_err("sibling reference must be rejected");
        assert_eq!(error.code(), "WYRD_SDK_400_INVALID_STATE_BUNDLE");
        let details = problem_details(&error);
        assert!(!details["owner"].is_null(), "owner detail is required");
        assert_eq!(
            details["card_ref"],
            serde_json::json!(wyrd_spec::reference::SiblingRef::from(expected_ref))
        );
        assert_eq!(details["reference_form"], "sibling");
    }

    #[test]
    /// Loads a complete hydrated Service graph locally and resolves its root and model aliases.
    ///
    /// # Panics
    /// Panics if the complete fixture cannot load or an expected alias/card assertion fails.
    fn loads_complete_service_graph_without_network() {
        let bundle = TestBundle::complete_service();
        let state = WyrdState::from_path(bundle.path()).expect("complete graph loads");
        assert_eq!(state.root_ref().kind, CardKind::Service);
        assert_eq!(state.service().kind, CardKind::Service);
        assert_eq!(
            state.card("model").expect("model alias resolves").kind,
            CardKind::Model
        );
    }

    /// Prove configure validates against the bundle, applies the environment
    /// precedence, freezes on first use even after shutdown, and keeps two
    /// states' contexts and pinned clients apart, all without network IO.
    ///
    /// # Panics
    /// Panics if the fixture cannot load or a configure assertion fails.
    #[tokio::test]
    async fn configured_service_context_is_immutable() {
        let bundle = TestBundle::complete_service();
        let options = |name: Option<&str>, version: Option<&str>, environment: Option<&str>| {
            ConfigureOptions {
                service_name: name.map(str::to_owned),
                service_version: version.map(str::to_owned),
                deployment_environment: environment.map(str::to_owned),
            }
        };
        let staging = Environment::from([(DEPLOYMENT_ENVIRONMENT_VAR, "staging")]);
        let state = WyrdState::from_path(bundle.path()).expect("bundle loads");
        for (refused, field) in [
            (options(Some("other"), None, None), "service_name"),
            (options(None, Some("9.9.9"), None), "service_version"),
            (options(Some(""), None, None), "service_name"),
            (options(None, None, Some("")), "deployment_environment"),
        ] {
            let error = state
                .configure_in(refused, &staging)
                .expect_err("invalid configure is refused");
            assert_eq!(error.code(), "WYRD_CLIENT_400_CONFIG_INVALID");
            assert_eq!(error.problem().details["field"], field);
        }
        state
            .configure_in(options(Some("service"), Some("1.0.0"), None), &staging)
            .expect("matching name and version configure");
        assert_eq!(state.deployment_environment(), Some("staging"));
        let frozen = state
            .configure_in(options(None, None, Some("production")), &staging)
            .expect_err("a second configure is refused");
        assert_eq!(frozen.code(), "WYRD_SDK_409_STATE_CONFIG_FROZEN");

        let explicit = WyrdState::from_path_with(bundle.path(), test_client()).expect("loads");
        explicit
            .configure_in(options(None, None, Some("production")), &staging)
            .expect("explicit environment wins over the variable");
        let unknown = WyrdState::from_path_with(bundle.path(), test_client()).expect("loads");
        unknown
            .configure_in(ConfigureOptions::default(), &Environment::from([]))
            .expect("defaults configure");
        assert_eq!(unknown.deployment_environment(), None);
        let pinned = explicit.client().expect("pinned client");
        assert_eq!(pinned.auth().deployment_environment(), Some("production"));
        assert_eq!(pinned.workload_uid(), state.root_ref().uid.as_ref());
        assert_eq!(
            unknown
                .client()
                .expect("pinned")
                .auth()
                .deployment_environment(),
            None
        );

        let used = WyrdState::from_path(bundle.path()).expect("loads");
        let _ = used.run();
        assert_eq!(
            used.configure(ConfigureOptions::default())
                .expect_err("a Run freezes defaults")
                .code(),
            "WYRD_SDK_409_STATE_CONFIG_FROZEN"
        );
        let closed = WyrdState::from_path(bundle.path()).expect("loads");
        closed
            .shutdown()
            .await
            .expect("an unstarted state shuts down");
        assert_eq!(
            closed
                .configure(ConfigureOptions::default())
                .expect_err("configure after shutdown is refused")
                .code(),
            "WYRD_SDK_409_STATE_CONFIG_FROZEN"
        );
    }

    /// A client with a static credential that never contacts a server.
    ///
    /// # Panics
    /// Panics if the static configuration cannot build a client.
    fn test_client() -> WyrdClient {
        WyrdClient::with_config(crate::config::ClientConfig {
            credential: Some(secrecy::SecretString::from("test-key")),
            ..crate::config::ClientConfig::default()
        })
        .expect("static config builds a client")
    }

    #[test]
    /// Rejects a locally valid Card that is not reachable from the Service root.
    ///
    /// # Panics
    /// Panics if fixture construction fails or root-closure validation accepts
    /// an orphaned Card.
    fn rejects_orphaned_card_outside_root_closure() {
        let mut bundle = TestBundle::complete_service();
        let orphan_ref = test_ref(CardKind::Model, "orphan", 9);
        bundle.add_card(
            "orphan",
            card(
                &orphan_ref,
                CardKind::Model,
                Spec::Model(model_spec()),
                Relationships::default(),
            ),
            &[],
        );
        bundle.write();

        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "unreachable",
        );
    }

    /// Prove every runtime-relevant typed accessor returns its native Rust
    /// projection while Verifier specs remain borrowed envelope specs.
    ///
    /// # Panics
    /// Panics if typed-card loading, alias resolution, or projection assertions fail.
    #[test]
    fn typed_accessors_return_native_rust_cards() {
        let bundle = TestBundle::with_typed_cards();
        let state = WyrdState::from_path(bundle.path()).expect("typed graph loads");
        assert_eq!(state.model("model").expect("model resolves").name, "model");
        assert_eq!(
            state.data("training_data").expect("data resolves").name,
            "training"
        );
        assert_eq!(
            state
                .agent("agent_triage")
                .expect("agent resolves")
                .card()
                .name,
            "triage"
        );
        assert_eq!(
            state.prompt("triage_prompt").expect("prompt resolves").name,
            "triage"
        );
        assert_eq!(
            state
                .verifier("quality_check")
                .expect("assert verifier resolves"),
            &assert_verifier()
        );
        let drift = state
            .verifier("model_drift")
            .expect("drift verifier resolves");
        assert_eq!(drift.description.as_deref(), Some("fixture drift"));
        assert!(matches!(
            drift.requirements.as_slice(),
            [requirement] if matches!(requirement.check, Check::Drift(_))
        ));
    }

    /// Prove two exact Model Card identities retain distinct native holders.
    ///
    /// # Panics
    /// Panics if the fixture cannot load, either alias is absent, or identity assertions fail.
    #[test]
    fn two_model_aliases_return_distinct_holders() {
        let bundle = TestBundle::complete_service();
        let state = WyrdState::from_path(bundle.path()).expect("typed graph loads");
        let primary = state.model("model").expect("primary model resolves");
        let backup = state.model("backup").expect("backup model resolves");
        assert!(!std::ptr::eq(primary, backup));
        assert_eq!(primary.uid, "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b02");
        assert_eq!(backup.uid, "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b03");
    }

    /// Prove duplicate aliases for one Prompt Card share one stored holder.
    ///
    /// # Panics
    /// Panics if the fixture cannot be rewritten or either prompt alias fails to resolve.
    #[test]
    fn duplicate_prompt_aliases_return_same_holder_address() {
        let mut bundle = TestBundle::with_typed_cards();
        let target = test_ref(CardKind::Prompt, "triage", 4);
        bundle.add_alias("triage_prompt_alt", &target);
        bundle.write();
        let state = WyrdState::from_path(bundle.path()).expect("typed graph loads");
        assert!(std::ptr::eq(
            state.prompt("triage_prompt").expect("prompt resolves"),
            state
                .prompt("triage_prompt_alt")
                .expect("prompt alias resolves")
        ));
    }

    /// Prove an old bundle whose Agent Prompt is still inline, and so has no
    /// registered Prompt Card identity, is refused as an invalid bundle rather
    /// than given a fabricated identity.
    ///
    /// # Panics
    /// Panics if the inline-only fixture loads or fails with another code.
    #[test]
    fn agent_with_inline_prompt_is_an_invalid_bundle() {
        let bundle = TestBundle::with_typed_cards();
        let agent_ref = test_ref(CardKind::Agent, "triage", 6);
        bundle.rewrite_card(&agent_ref, |card| {
            if let Spec::Agent(spec) = &mut card.spec {
                spec.prompt = InlineableRef::Inline(Box::new(prompt("inline")));
            }
        });
        bundle.write();
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "card_ref_key",
        );
    }

    /// Prove a hydrated Agent navigates to the same Prompt Card holder its
    /// explicit alias returns, and exposes the exact reference it pins.
    ///
    /// # Panics
    /// Panics if the fixture cannot load or the navigation differs.
    #[test]
    fn agent_prompt_returns_the_aliased_prompt_card() {
        let bundle = TestBundle::with_typed_cards();
        let state = WyrdState::from_path(bundle.path()).expect("typed graph loads");
        let agent = state.agent("agent_triage").expect("agent resolves");
        assert!(std::ptr::eq(
            agent.prompt(),
            state.prompt("triage_prompt").expect("prompt resolves")
        ));
        assert_eq!(
            agent.prompt_ref(),
            state
                .card_ref("triage_prompt")
                .expect("prompt ref resolves")
        );
    }

    /// Prove generic lookup returns each kind's typed holder, the envelope for
    /// kinds without one, and the strict unknown-alias refusal.
    ///
    /// # Panics
    /// Panics if the fixture cannot load or a lookup returns another variant.
    #[test]
    fn get_returns_the_kind_appropriate_hydrated_card() {
        let bundle = TestBundle::with_typed_cards();
        let state = WyrdState::from_path(bundle.path()).expect("typed graph loads");
        let Ok(HydratedCard::Agent(agent)) = state.get("agent_triage") else {
            panic!("agent alias returns an Agent");
        };
        assert!(std::ptr::eq(
            agent.prompt(),
            state.prompt("triage_prompt").expect("prompt resolves")
        ));
        assert!(matches!(
            state.get("triage_prompt"),
            Ok(HydratedCard::Prompt(_))
        ));
        assert!(matches!(state.get("model"), Ok(HydratedCard::Model(_))));
        assert!(matches!(
            state.get("training_data"),
            Ok(HydratedCard::Data(_))
        ));
        assert!(matches!(
            state.get("quality_check"),
            Ok(HydratedCard::Envelope(card)) if card.kind == CardKind::Verifier
        ));
        let Err(unknown) = state.get("missing") else {
            panic!("unknown alias is refused");
        };
        assert_eq!(unknown.code(), "WYRD_SDK_404_UNKNOWN_ALIAS");
        let Err(mismatch) = state.agent("triage_prompt") else {
            panic!("typed mismatch is refused");
        };
        assert_eq!(mismatch.code(), "WYRD_SDK_400_CARD_KIND_MISMATCH");
    }

    /// Prove an Agent prompt target absent from the validated graph fails as an
    /// invalid bundle instead of becoming an unknown runtime alias.
    ///
    /// # Panics
    /// Panics if the malformed fixture is accepted or the expected error details are absent.
    #[test]
    fn agent_prompt_rejects_missing_target() {
        let bundle = TestBundle::with_typed_cards();
        let agent_ref = test_ref(CardKind::Agent, "triage", 6);
        let missing = test_ref(CardKind::Prompt, "missing", 11);
        bundle.rewrite_card(&agent_ref, |card| {
            if let Spec::Agent(spec) = &mut card.spec {
                spec.prompt = InlineableRef::Ref(missing);
            }
        });
        bundle.write();
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "owner",
        );
    }

    /// Prove an Agent prompt target with another kind fails closed at bundle
    /// load rather than being coerced into a Prompt holder.
    ///
    /// # Panics
    /// Panics if the wrong-kind fixture loads or fails with another code.
    #[test]
    fn agent_prompt_rejects_non_prompt_target() {
        let bundle = TestBundle::with_typed_cards();
        let agent_ref = test_ref(CardKind::Agent, "triage", 6);
        let model_ref = test_ref(CardKind::Model, "model", 2);
        bundle.rewrite_card(&agent_ref, |card| {
            if let Spec::Agent(spec) = &mut card.spec {
                spec.prompt = InlineableRef::Ref(model_ref);
            }
        });
        bundle.write();
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "card_ref",
        );
    }

    /// Prove native holders retain only declarative metadata while verified
    /// model and data payloads remain available through state artifact paths.
    ///
    /// # Panics
    /// Panics if artifact setup, state loading, file reads, or holder metadata assertions fail.
    #[test]
    fn model_and_data_artifacts_remain_external_to_holders() {
        let mut bundle = TestBundle::with_artifact();
        let data_ref = test_ref(CardKind::Data, "training", 12);
        let data_artifact = TestArtifact {
            relative_path: "training.bin".to_owned(),
            bytes: b"training".to_vec(),
            content_type: Some("application/octet-stream".to_owned()),
        };
        bundle.add_card(
            "training",
            card(
                &data_ref,
                CardKind::Data,
                Spec::Data(data_spec()),
                Relationships::default(),
            ),
            &[data_artifact],
        );
        let root_ref = test_ref(CardKind::Service, "service", 1);
        bundle.rewrite_card(&root_ref, |card| {
            if let Spec::Service(spec) = &mut card.spec {
                spec.components.push(ServiceComponent {
                    alias: "training".to_owned(),
                    card_ref: Ref::Ref(data_ref.clone()),
                    verified_by: Vec::new(),
                    source: None,
                    config: BTreeMap::new(),
                    credential_refs: Vec::new(),
                });
            }
        });
        bundle.write();
        let state = WyrdState::from_path(bundle.path()).expect("artifact graph loads");
        let model_artifact = &artifacts(&state, "model")[0];
        let data_artifact = &artifacts(&state, "training")[0];
        assert_eq!(
            fs::read(&model_artifact.local_path).expect("model bytes read"),
            b"weights"
        );
        assert_eq!(
            fs::read(&data_artifact.local_path).expect("data bytes read"),
            b"training"
        );
        assert_eq!(
            state
                .model("model")
                .expect("model holder resolves")
                .metadata
                .card_refs
                .len(),
            0
        );
        assert_eq!(
            state
                .data("training")
                .expect("data holder resolves")
                .metadata
                .stats
                .byte_count,
            0
        );
    }

    /// Prove every typed accessor reports the requested and actual kinds.
    ///
    /// # Panics
    /// Panics if the fixture cannot load or any wrong-kind lookup is unexpectedly accepted.
    #[test]
    fn each_typed_accessor_reports_expected_and_actual_kind() {
        let bundle = TestBundle::with_typed_cards();
        let state = WyrdState::from_path(bundle.path()).expect("typed graph loads");
        macro_rules! assert_wrong_kind {
            ($lookup:expr) => {{
                let Err(error) = $lookup else {
                    panic!("wrong-kind lookup must fail");
                };
                assert_eq!(error.code(), "WYRD_SDK_400_CARD_KIND_MISMATCH");
                let details = problem_details(&error);
                assert!(!details["expected_kind"].is_null());
                assert!(!details["actual_kind"].is_null());
                assert!(!details["card_ref"].is_null());
            }};
        }
        assert_wrong_kind!(state.agent("model"));
        assert_wrong_kind!(state.prompt("model"));
        assert_wrong_kind!(state.model("agent_triage"));
        assert_wrong_kind!(state.data("agent_triage"));
        assert_wrong_kind!(state.verifier("agent_triage"));
    }

    /// Prove generic Card access remains available for unprojected kinds.
    ///
    /// # Panics
    /// Panics if the typed fixture cannot load or either generic Card assertion fails.
    #[test]
    fn generic_card_supports_unprojected_kinds() {
        let bundle = TestBundle::with_typed_cards();
        let state = WyrdState::from_path(bundle.path()).expect("typed graph loads");
        assert_eq!(
            state.card("quality_check").expect("verifier card").kind,
            CardKind::Verifier
        );
        assert_eq!(
            state.card("model_drift").expect("drift card").kind,
            CardKind::Verifier
        );
    }

    #[test]
    /// Confirms aliases for one Card resolve the same stored envelope address.
    ///
    /// # Panics
    /// Panics if alias fixture setup, state loading, or pointer identity checks fail.
    fn aliases_for_same_card_resolve_same_address() {
        let mut bundle = TestBundle::complete_service();
        let target = test_ref(CardKind::Model, "model", 2);
        bundle.add_alias("model-alt", &target);
        bundle.write();
        let state = WyrdState::from_path(bundle.path()).expect("complete graph loads");
        assert!(std::ptr::eq(
            state.card("model").expect("model resolves"),
            state.card("model-alt").expect("alias resolves")
        ));
    }

    #[test]
    /// Confirms persisted aliases are returned in deterministic lexical order.
    ///
    /// # Panics
    /// Panics if the fixture cannot load or the sorted alias list differs from the contract.
    fn aliases_are_stably_sorted() {
        let mut bundle = TestBundle::complete_service();
        bundle.add_alias("aaa", &test_ref(CardKind::Model, "model", 2));
        bundle.add_alias("zzz", &test_ref(CardKind::Model, "model", 2));
        bundle.write();
        let state = WyrdState::from_path(bundle.path()).expect("complete graph loads");
        assert_eq!(
            state.aliases().collect::<Vec<_>>(),
            vec!["aaa", "backup", "model", "root", "zzz"]
        );
    }

    #[test]
    /// Rejects a path without hydrated metadata using the stable unhydrated error.
    ///
    /// # Panics
    /// Panics if the temporary fixture cannot be created or the expected rejection is absent.
    fn rejects_missing_manifest_as_unhydrated() {
        let bundle = tempdir().expect("test tempdir is available");
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_UNHYDRATED_ARTIFACT",
            "path",
        );
    }

    #[test]
    /// Rejects metadata-only bundles because `WyrdState` requires complete
    /// hydration, and prescribes a complete pull as the recovery.
    ///
    /// # Panics
    /// Panics if fixture rewriting fails, the expected unhydrated error is not
    /// returned, or its remediation does not prescribe a complete pull.
    fn rejects_metadata_only_bundle_as_unhydrated() {
        let mut bundle = TestBundle::complete_service();
        bundle.rewrite_manifest(|manifest| manifest.mode = BundleMode::MetadataOnly);
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_UNHYDRATED_ARTIFACT",
            "path",
        );
        assert_pull_recovery(WyrdState::from_path(bundle.path()));
    }

    #[test]
    /// Rejects the retired `wyrd/hydrated-bundle/v1` header: no compatibility
    /// reader exists, and the recovery is a fresh complete pull.
    ///
    /// # Panics
    /// Panics if fixture rewriting fails, the retired header is accepted, or
    /// the remediation does not prescribe a complete pull.
    fn rejects_retired_bundle_api_version() {
        let mut bundle = TestBundle::complete_service();
        bundle.rewrite_manifest(|manifest| {
            manifest.api_version = "wyrd/hydrated-bundle/v1".to_owned();
        });
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "api_version",
        );
        assert_pull_recovery(WyrdState::from_path(bundle.path()));
    }

    #[test]
    /// Rejects manifests whose declared Card count disagrees with their contents.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or count validation does not return the expected error.
    fn rejects_inconsistent_manifest_counts() {
        let mut bundle = TestBundle::complete_service();
        bundle.rewrite_manifest(|manifest| manifest.card_count += 1);
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "card_count",
        );
    }

    #[test]
    /// Rejects a Card bundle whose manifest root is not a Service Card.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or root-kind validation accepts the malformed bundle.
    fn rejects_non_service_root() {
        let mut bundle = TestBundle::complete_service();
        bundle.rewrite_manifest(|manifest| manifest.root.kind = CardKind::Model);
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "root",
        );
    }

    #[test]
    /// Rejects a manifest root whose identity differs from the loaded root Card.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or identity validation returns no error.
    fn rejects_root_manifest_identity_mismatch() {
        let mut bundle = TestBundle::complete_service();
        bundle.rewrite_manifest(|manifest| {
            manifest.root.name = CardName::new("other").expect("fixture name is valid");
        });
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "root",
        );
    }

    #[test]
    /// Rejects a root `CardRef` without the UID required for hydrated identity.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or UID validation accepts the malformed root.
    fn rejects_root_without_uid() {
        let mut bundle = TestBundle::complete_service();
        bundle.rewrite_manifest(|manifest| manifest.root.uid = None);
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "root",
        );
    }

    #[test]
    /// Rejects a child Card that omits its durable UID.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or child identity validation accepts the missing UID.
    fn rejects_child_without_uid() {
        let bundle = TestBundle::complete_service();
        let child = test_ref(CardKind::Model, "model", 2);
        bundle.rewrite_card(&child, |card| card.metadata.uid = None);
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "path",
        );
    }

    #[test]
    /// Rejects a manifest `CardRef` that does not match its persisted Card envelope.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or manifest identity validation misses the mismatch.
    fn rejects_manifest_card_identity_mismatch() {
        let mut bundle = TestBundle::complete_service();
        bundle.rewrite_manifest(|manifest| {
            manifest.cards[1].card_ref.name =
                CardName::new("other").expect("fixture name is valid");
        });
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "manifest_card_ref",
        );
    }

    #[test]
    /// Rejects duplicate exact `CardRef`s rather than silently replacing a loaded Card.
    ///
    /// # Panics
    /// Panics if fixture assumptions fail or duplicate-identity validation accepts the bundle.
    fn rejects_duplicate_exact_card_ref() {
        let mut bundle = TestBundle::complete_service();
        let model = test_ref(CardKind::Model, "model", 2);
        let duplicate = bundle
            .cards
            .borrow()
            .get(&model.to_string())
            .cloned()
            .expect("fixture model exists");
        bundle.cards.borrow_mut().insert(
            test_ref(CardKind::Model, "backup", 3).to_string(),
            duplicate,
        );
        bundle.manifest.cards[2].card_ref = model.clone();
        bundle.manifest.cards[2].aliases = vec!["backup".to_owned()];
        bundle.write();
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "card_ref",
        );
    }

    #[test]
    /// Rejects an alias that points to a different Card than its existing projection.
    ///
    /// # Panics
    /// Panics if alias fixture setup fails or conflicting-alias validation is bypassed.
    fn rejects_conflicting_alias() {
        let mut bundle = TestBundle::complete_service();
        bundle.add_alias("model", &test_ref(CardKind::Model, "backup", 3));
        bundle.write();
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "alias",
        );
    }

    #[test]
    /// Rejects an alias projection whose `CardRef` disagrees with the manifest index.
    ///
    /// # Panics
    /// Panics if fixture writing fails or projection validation accepts the mismatch.
    fn rejects_alias_projection_mismatch() {
        let bundle = TestBundle::complete_service();
        write_yaml(
            &bundle.path().join("aliases/model.yaml"),
            &serde_json::json!({ "alias": "model", "card_ref": test_ref(CardKind::Model, "backup", 3), "card_path": "cards/model/card.yaml" }),
        );
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "alias",
        );
    }

    #[test]
    /// Rejects a relationship projection that differs from the Card envelope.
    ///
    /// # Panics
    /// Panics if fixture writing fails or relationship projection validation misses the mismatch.
    fn rejects_relationship_projection_mismatch() {
        let bundle = TestBundle::complete_service();
        write_yaml(
            &bundle.path().join("cards/root/relationships.yaml"),
            &Relationships::default(),
        );
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "relationships_path",
        );
    }

    #[test]
    /// Rejects an artifact inventory projection that omits the manifest entries.
    ///
    /// # Panics
    /// Panics if fixture writing fails or inventory validation accepts the mismatch.
    fn rejects_artifact_inventory_projection_mismatch() {
        let bundle = TestBundle::with_artifact();
        write_yaml(
            &bundle.path().join("cards/model/artifacts.yaml"),
            &Vec::<BundleArtifactManifest>::new(),
        );
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "inventory_path",
        );
    }

    #[test]
    /// Rejects a relationship that targets a Card absent from the loaded graph.
    ///
    /// # Panics
    /// Panics if fixture mutation or projection writing fails, or the missing target is accepted.
    fn rejects_missing_relationship_target() {
        let bundle = TestBundle::complete_service();
        let child = test_ref(CardKind::Model, "model", 2);
        bundle.rewrite_card(&test_ref(CardKind::Service, "service", 1), |card| {
            let Spec::Service(spec) = &mut card.spec else {
                panic!("fixture root is a Service");
            };
            spec.components[0].card_ref = Ref::Ref(CardRef {
                name: CardName::new("missing").expect("fixture name is valid"),
                ..child
            });
        });
        bundle.write();
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "card_ref",
        );
    }

    #[test]
    /// Rejects authored nested path references that should have been hydrated to `CardRef`s.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or unresolved-path validation accepts the bundle.
    fn rejects_unresolved_nested_path_reference() {
        let bundle = TestBundle::complete_service();
        bundle.rewrite_card(&test_ref(CardKind::Service, "service", 1), |card| {
            if let Spec::Service(spec) = &mut card.spec {
                spec.components[0].card_ref = Ref::Path(PathBuf::from("nested/model.yaml"));
            }
        });
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "path",
        );
    }

    /// Reject a registration-only sibling in a top-level Service component.
    ///
    /// # Panics
    /// Panics if sibling validation does not return the expected structured rejection.
    #[test]
    fn rejects_top_level_sibling_reference() {
        let bundle = TestBundle::complete_service();
        let sibling = test_ref(CardKind::Model, "model", 2);
        bundle.rewrite_card(&test_ref(CardKind::Service, "service", 1), |card| {
            if let Spec::Service(spec) = &mut card.spec {
                spec.components[0].card_ref = Ref::Sibling {
                    sibling: (&sibling).into(),
                };
            }
        });

        assert_sibling_error(WyrdState::from_path(bundle.path()), &sibling);
    }

    /// Reject a sibling in the prompt slot of a nested inline Agent.
    ///
    /// # Panics
    /// Panics if nested sibling validation does not return the expected structured rejection.
    #[test]
    fn rejects_nested_inline_agent_prompt_sibling_reference() {
        let sibling = test_ref(CardKind::Model, "model", 2);
        let mut bundle = TestBundle::complete_service();
        bundle.with_nested_prompt(sibling.clone(), true);

        assert_sibling_error(WyrdState::from_path(bundle.path()), &sibling);
    }

    /// Load the nested inline Agent when its prompt uses a durable reference.
    ///
    /// # Panics
    /// Panics if the durable nested reference cannot load or resolve to the judge Verifier Card.
    #[test]
    fn loads_nested_inline_agent_prompt_durable_reference() {
        let target = test_ref(CardKind::Model, "model", 2);
        let mut bundle = TestBundle::complete_service();
        let verifier_ref = bundle.with_nested_prompt(target, false);
        let state = WyrdState::from_path(bundle.path()).expect("durable nested ref loads");

        assert_eq!(
            state.card_ref("judge").expect("judge Verifier resolves"),
            &verifier_ref
        );
    }

    #[test]
    /// Rejects a durable spec reference that is not represented in the hydrated graph.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or graph-closure validation accepts the absent reference.
    fn rejects_spec_ref_absent_from_graph() {
        let bundle = TestBundle::complete_service();
        bundle.rewrite_card(&test_ref(CardKind::Service, "service", 1), |card| {
            if let Spec::Service(spec) = &mut card.spec {
                spec.components[0].card_ref = Ref::Ref(test_ref(CardKind::Model, "missing", 4));
            }
        });
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "owner",
        );
    }

    #[test]
    /// Rejects manifest Card paths that escape the Card bundle root.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or path confinement accepts the escaping path.
    fn rejects_escaping_manifest_path() {
        let mut bundle = TestBundle::complete_service();
        bundle.rewrite_manifest(|manifest| manifest.cards[0].card_path = "../card.yaml".to_owned());
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "path",
        );
    }

    #[test]
    /// Rejects aliases containing path traversal components.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or alias confinement accepts the unsafe alias.
    fn rejects_unsafe_alias() {
        let mut bundle = TestBundle::complete_service();
        bundle
            .rewrite_manifest(|manifest| manifest.cards[1].aliases = vec!["../escape".to_owned()]);
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "alias",
        );
    }

    #[test]
    /// Rejects an artifact manifest whose local payload is missing.
    ///
    /// # Panics
    /// Panics if fixture deletion fails or payload validation accepts the missing file.
    fn rejects_missing_artifact_payload() {
        let bundle = TestBundle::with_artifact();
        fs::remove_file(bundle.path().join("cards/model/artifacts/weights.bin"))
            .expect("fixture payload exists");
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "path",
        );
    }

    #[test]
    /// Rejects an artifact path that resolves to a directory instead of a regular file.
    ///
    /// # Panics
    /// Panics if fixture replacement fails or payload validation accepts the directory.
    fn rejects_non_file_artifact_payload() {
        let bundle = TestBundle::with_artifact();
        fs::remove_file(bundle.path().join("cards/model/artifacts/weights.bin"))
            .expect("fixture payload exists");
        fs::create_dir(bundle.path().join("cards/model/artifacts/weights.bin"))
            .expect("fixture directory creates");
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "path",
        );
    }

    #[cfg(unix)]
    #[test]
    /// Rejects an artifact symlink that escapes the bundle root.
    ///
    /// # Panics
    /// Panics if symlink setup fails or path confinement accepts the external target.
    fn rejects_symlinked_artifact_escape() {
        let bundle = TestBundle::with_artifact();
        let payload = bundle.path().join("cards/model/artifacts/weights.bin");
        fs::remove_file(&payload).expect("fixture payload exists");
        std::os::unix::fs::symlink("/etc/hosts", payload).expect("fixture symlink creates");
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "path",
        );
    }

    #[cfg(not(unix))]
    #[test]
    /// Keeps the artifact symlink regression test portable on non-Unix systems.
    ///
    /// # Panics
    /// This no-op has no panic path.
    fn rejects_symlinked_artifact_escape() {}

    /// Reject a metadata manifest symlink whose target is outside the bundle.
    ///
    /// The stable invalid-bundle error must retain the manifest path detail so
    /// callers can identify the rejected projection without exposing the
    /// external target path.
    ///
    /// # Panics
    /// Panics if symlink setup fails or metadata path confinement accepts the external target.
    #[cfg(unix)]
    #[test]
    fn rejects_external_metadata_symlink() {
        let bundle = TestBundle::complete_service();
        let external = tempdir().expect("external fixture tempdir is available");
        let target = external.path().join("metadata.yaml");
        fs::write(&target, "apiVersion: wyrd/bundle/v1\n")
            .expect("external metadata fixture writes");
        fs::remove_file(bundle.path().join("metadata.yaml"))
            .expect("bundle metadata fixture exists");
        std::os::unix::fs::symlink(&target, bundle.path().join("metadata.yaml"))
            .expect("external metadata symlink creates");

        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "path",
        );
    }

    /// Keep the Unix-only metadata symlink regression test portable.
    ///
    /// # Panics
    /// This no-op has no panic path.
    #[cfg(not(unix))]
    #[test]
    fn rejects_external_metadata_symlink() {}

    #[test]
    /// Rejects an artifact manifest whose expected size differs from the local payload.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or size verification accepts the mismatch.
    fn rejects_artifact_size_mismatch() {
        let mut bundle = TestBundle::with_artifact();
        bundle.rewrite_manifest(|manifest| manifest.cards[1].artifacts[0].size_bytes += 1);
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "expected_size",
        );
    }

    #[test]
    /// Rejects an artifact whose SHA-256 digest differs from its manifest digest.
    ///
    /// # Panics
    /// Panics if fixture mutation fails or digest verification accepts the mismatch.
    fn rejects_artifact_digest_mismatch() {
        let bundle = TestBundle::with_artifact();
        bundle.rewrite_artifact(
            &test_ref(CardKind::Model, "model", 2),
            "weights.bin",
            b"corrupt",
        );
        assert_error(
            WyrdState::from_path(bundle.path()),
            "WYRD_SDK_400_INVALID_STATE_BUNDLE",
            "expected_sha256",
        );
    }

    #[test]
    /// Reports a stable unknown-alias error including the available graph aliases.
    ///
    /// # Panics
    /// Panics if the graph cannot load or the unknown-alias details differ from the contract.
    fn unknown_alias_lists_available_aliases() {
        let bundle = TestBundle::complete_service();
        let state = WyrdState::from_path(bundle.path()).expect("complete graph loads");
        let error = state.card("missing").expect_err("unknown alias rejects");
        assert_eq!(error.code(), "WYRD_SDK_404_UNKNOWN_ALIAS");
        assert_eq!(
            problem_details(&error)["available_aliases"],
            serde_json::json!(["backup", "model", "root"])
        );
    }

    #[test]
    /// Confirms artifact paths are absolute, bundle-confined, and content-verified.
    ///
    /// # Panics
    /// Panics if artifact loading, canonicalization, or path and metadata assertions fail.
    fn artifact_paths_are_absolute_confined_and_verified() {
        let bundle = TestBundle::with_artifact();
        let state = WyrdState::from_path(bundle.path()).expect("complete artifact graph loads");
        let artifact = &artifacts(&state, "model")[0];
        assert!(artifact.local_path.is_absolute());
        assert!(
            artifact
                .local_path
                .starts_with(fs::canonicalize(bundle.path()).expect("fixture root canonicalizes"))
        );
        assert_eq!(artifact.size_bytes, 7);
        assert_eq!(
            artifact.content_type.as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(
            state
                .artifact_dir("model")
                .expect("artifact dir resolves")
                .expect("artifact dir exists"),
            artifact
                .local_path
                .parent()
                .expect("artifact parent exists")
        );
    }

    /// A provider failure is primary and keeps the drain's code as secondary
    /// detail; a provider success passes the drain's own result through.
    ///
    /// # Panics
    ///
    /// Panics when a settlement that must fail succeeds, when a failed
    /// settlement is not the expected timeout or failure variant, or when a
    /// code, `native_code` detail, or passed-through drain result differs.
    #[test]
    fn telemetry_flush_failure_settles_with_the_native_drain() {
        use super::TelemetryFlushFailure;

        let native = WyrdError::SdkBifrostClosed {
            message: "closed".to_owned(),
            details: serde_json::json!({}),
        };
        let both = TelemetryFlushFailure::settle(
            Some(TelemetryFlushFailure::timeout("force_flush returned false")),
            Err(native.clone()),
        )
        .expect_err("telemetry timeout must fail");
        assert_eq!(both.code(), "WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT");
        let WyrdError::SdkTelemetryFlushTimeout { details, .. } = &both else {
            panic!("expected the timeout variant, got {both:?}");
        };
        assert_eq!(details["native_code"], "WYRD_SDK_409_BIFROST_CLOSED");

        let only = TelemetryFlushFailure::settle(
            Some(TelemetryFlushFailure::failed("ValueError")),
            Ok(()),
        )
        .expect_err("telemetry failure must fail");
        assert_eq!(only.code(), "WYRD_SDK_503_TELEMETRY_FLUSH_FAILED");
        let WyrdError::SdkTelemetryFlushFailed { details, .. } = &only else {
            panic!("expected the failure variant, got {only:?}");
        };
        assert!(details["native_code"].is_null());

        let native_only =
            TelemetryFlushFailure::settle(None, Err(native)).expect_err("drain failure");
        assert_eq!(native_only.code(), "WYRD_SDK_409_BIFROST_CLOSED");
        assert!(TelemetryFlushFailure::settle(None, Ok(())).is_ok());
    }
}
