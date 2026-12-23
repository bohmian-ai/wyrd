//! Python projections for the Rust-owned Wyrd client SDK.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::exceptions::PyTimeoutError;
use pyo3::prelude::*;
use pyo3::sync::MutexExt;
use pyo3::types::{PyAny, PyDict, PyMapping, PyModule, PyTuple};
use serde_json::Value;
use tempfile::{TempDir, tempdir};
use wyrd_cards::card_ref::{CardRefPy, Kind};
use wyrd_cards::{agent::PyAgentCard, data::DataCard, model::ModelCard, prompt::PromptCard};
use wyrd_client::cards::{BundleMode, CardSelector, Cards, PullSummary};
use wyrd_interfaces::error::{CardPyResult, WyrdPyError};
use wyrd_loader::{DeclarationInput, LoadError};
use wyrd_semver::{VersionBlock, VersionBump, VersionSpec};
use wyrd_spec::api_version::ApiVersion;
use wyrd_spec::card::requirement::RequirementSelection;
use wyrd_spec::envelope::{Card, CardKind, Metadata};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::protected::ProtectedExecutionRequest;
use wyrd_spec::query::MetadataQuery;
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::{
    CardDeclarationOutcome, CardInventoryResponse, CardLifecycleStatus, CardListOrder,
    CardLookupItem, CardLookupRequest, CardSummary, DeclarationOutcomeKind, DeclarationReceipt,
    ListCardsRequest, ListCardsResponse, ListRepositoriesRequest, RelatedCardsRequest,
    RelatedDirection, RepositoryEntry, RepositoryShow,
};
use wyrd_spec::verification::execution::{RequirementHistoryPosition, RequirementHistoryRequest};

use wyrd_client::state::{ConfigureOptions, DeclareOptions, TelemetryFlushFailure, WyrdState};

use crate::bifrost::PyTableConfig;
use crate::client::PyWyrdClient;
use crate::observe::{PyRun, invalid_argument, json_value};

/// Python state hydration boundary and all-or-nothing holder owner.
mod hydrator;
/// Python Card declaration boundary and prepared-declaration owner.
mod registry;

use hydrator::{PythonLoadConfig, PythonStateHydrator};
use registry::PythonCardRegistry;

/// Immutable Python projection of one complete Card envelope.
#[pyclass(module = "wyrd.state", name = "CardEnvelope", frozen)]
pub struct PyCardEnvelope {
    /// Complete native Card retained as the projection source of truth,
    /// shared with the hydrated state that loaded it.
    card: Arc<Card>,
    /// Exact identity validated during bundle loading or by the registry read.
    card_ref: CardRef,
    /// Stable aliases resolving to this exact Card; nonempty for hydrated
    /// state and empty for a registry read, which belongs to no graph.
    aliases: Vec<String>,
}

/// Python wrapper for a locally hydrated `WyrdState`.
#[pyclass(
    module = "wyrd.state",
    name = "WyrdState",
    skip_from_py_object,
    weakref
)]
pub struct PyWyrdState {
    /// Native immutable validated graph.
    inner: WyrdState,
    /// Generic Card projections by exact `CardRef`.
    envelopes: BTreeMap<String, Py<PyCardEnvelope>>,
    /// Hydrated Agent holders by exact `CardRef`.
    agents: BTreeMap<String, Py<PyAgentCard>>,
    /// Hydrated Prompt holders by exact `CardRef`.
    prompts: BTreeMap<String, Py<PromptCard>>,
    /// Loaded Model holders by exact `CardRef`.
    models: BTreeMap<String, Py<ModelCard>>,
    /// Loaded Data holders by exact `CardRef`.
    data: BTreeMap<String, Py<DataCard>>,
    /// The `wyrd.otel._ManagedTelemetry` handle over the providers
    /// `configure` installed, flushed by `flush` and `shutdown`.
    telemetry: OnceLock<Py<PyAny>>,
    /// Serializes `start_telemetry`'s check, install, and publication, so a
    /// concurrent call on this state waits for the first instead of losing
    /// the global install to it. Traversal and readers use `telemetry` alone.
    telemetry_setup: Mutex<()>,
    /// This state's process-unique identity, carried by its Runs so its
    /// `http_auth` reads only its own innermost active Run.
    token: u64,
}

/// The next [`PyWyrdState::token`]; never reused within a process.
static NEXT_STATE_TOKEN: AtomicU64 = AtomicU64::new(0);

#[pymethods]
impl PyWyrdState {
    /// Load and eagerly hydrate a complete local Service bundle, fixing the
    /// client its server calls run as.
    ///
    /// The native graph is loaded first while detached from the GIL. Python
    /// mappings are then normalized and each exact `CardRef` is hydrated once;
    /// construction publishes in order: envelopes, Prompts, Agents, Models,
    /// then Data. Loading reads no registry and opens no connection. A failed
    /// local read or interface load leaves no published Python state; local
    /// reads may be partial before failure and callers may retry from the
    /// original path.
    ///
    /// With `client`, Bifrost startup and every `observe.verify` of this state
    /// run as that client. Without it, the state resolves the ambient chain
    /// once, at its first server call, and keeps that client.
    ///
    /// ```python
    /// from wyrd.state import WyrdState
    ///
    /// state = WyrdState.from_path("./bundle", client)
    /// model = state.model("fraud-model")
    /// ```
    ///
    /// # Arguments
    /// * `path` - The Card bundle directory, as `cards.pull` publishes it.
    /// * `client` - The `WyrdClient` this state's server calls run as, or
    ///   `None` for the ambient chain.
    /// * `interfaces` - Model and Data interfaces keyed by alias.
    /// * `load_kwargs` - Loader options keyed by alias.
    /// * `trusted_artifact_hashes` - Trusted artifact manifest hashes keyed by alias.
    ///
    /// # Errors
    ///
    /// Returns a stable SDK error for malformed bundles, mapping conversion,
    /// Card-kind conflicts, runtime loader failures, or Python allocation.
    #[staticmethod]
    #[pyo3(signature = (path, client=None, *, interfaces=None, load_kwargs=None, trusted_artifact_hashes=None))]
    fn from_path(
        py: Python<'_>,
        path: PathBuf,
        client: Option<PyRef<'_, PyWyrdClient>>,
        interfaces: Option<&Bound<'_, PyMapping>>,
        load_kwargs: Option<&Bound<'_, PyMapping>>,
        trusted_artifact_hashes: Option<&Bound<'_, PyMapping>>,
    ) -> CardPyResult<Self> {
        let client = client.map(|client| client.inner().clone());
        let inner = py
            .detach(|| match client {
                Some(client) => WyrdState::from_path_with(&path, client),
                None => WyrdState::from_path(&path),
            })
            .map_err(WyrdPyError::from)?;
        Self::hydrated(py, inner, interfaces, load_kwargs, trusted_artifact_hashes)
    }

    /// Declare a Card file or an authored Card graph and return its eagerly
    /// hydrated state, ready to run.
    ///
    /// The online counterpart of `from_path`: the file and the files its
    /// `./path` references name, or the authored Card and everything it
    /// references, are declared as `Cards.declare` declares them, under the
    /// registry's usual version rules, the declared root's complete graph is pulled and
    /// validated, and Python holders are hydrated exactly as `from_path`
    /// hydrates them. The declaration, the pull, and every later server call
    /// run as one client. Without `bundle_dir`, the bundle stays private:
    /// its metadata is deleted before this returns, and artifact payloads
    /// stay until the state, its runs, and every Model or Data holder drop.
    ///
    /// ```python
    /// from wyrd import WyrdState
    ///
    /// state = WyrdState.declare("support-reply.yaml")
    /// run = state.run()
    /// ```
    ///
    /// # Arguments
    /// * `path` - The root Service: its Card file, or an authored Card.
    /// * `client` - The `WyrdClient` every call runs as, or `None` for the
    ///   ambient chain.
    /// * `bundle_dir` - A caller-owned directory to publish the bundle to,
    ///   which persists and loads offline with `from_path`.
    /// * `interfaces` - Model and Data interfaces keyed by alias.
    /// * `load_kwargs` - Loader options keyed by alias.
    /// * `trusted_artifact_hashes` - Trusted artifact manifest hashes keyed by alias.
    ///
    /// # Errors
    ///
    /// Returns the loader, registry, and pull errors `WyrdState::declare_with`
    /// documents, then `from_path`'s hydration errors. A failure after the
    /// registry accepted the declaration leaves it committed.
    #[staticmethod]
    #[pyo3(signature = (path, client=None, *, bundle_dir=None, interfaces=None, load_kwargs=None, trusted_artifact_hashes=None))]
    fn declare(
        py: Python<'_>,
        path: &Bound<'_, PyAny>,
        client: Option<PyRef<'_, PyWyrdClient>>,
        bundle_dir: Option<PathBuf>,
        interfaces: Option<&Bound<'_, PyMapping>>,
        load_kwargs: Option<&Bound<'_, PyMapping>>,
        trusted_artifact_hashes: Option<&Bound<'_, PyMapping>>,
    ) -> CardPyResult<Self> {
        let input = crate::verify::definitions::declarable(path).ok_or_else(|| {
            invalid_argument("path", "expected a Card file path or an authored Card")
        })?;
        let options = DeclareOptions {
            client: client.map(|client| client.inner().clone()),
            bundle_dir,
        };
        let inner = crate::trace::block_on(py, WyrdState::declare_with(input, options))
            .map_err(WyrdPyError::from)?;
        Self::hydrated(py, inner, interfaces, load_kwargs, trusted_artifact_hashes)
    }

    /// Install the global OpenTelemetry tracer, meter, and logger providers
    /// exporting spans, metrics, and logs to this state's server as the
    /// state's client.
    ///
    /// Delegates to `wyrd.otel._start_telemetry`: the providers share one
    /// Resource naming this state's Service release and configured deployment
    /// environment, which fixes the state's configuration. The stock
    /// OTLP/HTTP exporters refresh the client's token on every export, and
    /// spans started inside `with state.run(...)` carry that Run and Card. A
    /// second call is idempotent, including one made while the first is
    /// installing, which waits for it; `shutdown` flushes only these
    /// providers. A failed call installs nothing and can be retried.
    ///
    /// # Errors
    ///
    /// Raises `WYRD_SDK_409_TELEMETRY_PROVIDER_EXISTS` when the application
    /// already installed its own tracer, meter, or logger provider, `ImportError` naming the
    /// `otel` extra when it is not installed, and the credential error when
    /// the state's client cannot resolve.
    #[pyo3(name = "_start_telemetry")]
    fn start_telemetry(&self, py: Python<'_>) -> PyResult<()> {
        if self.telemetry.get().is_some() {
            return Ok(());
        }
        // Detaches while waiting so the running setup can take the GIL. The
        // gate guards no data, so a poisoned lock is still usable.
        let _setup = self
            .telemetry_setup
            .lock_py_attached(py)
            .unwrap_or_else(PoisonError::into_inner);
        if self.telemetry.get().is_some() {
            return Ok(());
        }
        let client =
            PyWyrdClient::from_native(self.inner.client().map_err(WyrdPyError::from)?.clone());
        // A Python failure, such as the ImportError naming the `otel` extra,
        // propagates unchanged rather than as a generic boundary error.
        let service = self.inner.root_ref();
        let provider = py.import("wyrd.otel")?.call_method1(
            "_start_telemetry",
            (
                client,
                service.name.as_str(),
                service.version.as_str(),
                self.inner.deployment_environment(),
            ),
        )?;
        if provider.is_none() {
            return Err(WyrdPyError::from(WyrdError::SdkTelemetryProviderExists {
                message: "an OpenTelemetry provider is already installed".to_owned(),
                details: serde_json::json!({}),
            })
            .into());
        }
        let _ = self.telemetry.set(provider.unbind());
        Ok(())
    }

    /// Connect this state's one Bifrost writer, as the state's client, and
    /// describe both fixed tables.
    ///
    /// The client is the one the state was created with, else the ambient one
    /// it resolved. Synchronous because a caller starts Bifrost once at
    /// application start, not on a hot path.
    ///
    /// # Arguments
    /// * `table` - The handle's active write table, or `None`.
    /// * `client_byte_limit_bytes` - The handle-wide ingestion byte budget, or
    ///   `None` for 256 MiB.
    ///
    /// # Errors
    ///
    /// Raises `WYRD_SDK_409_BIFROST_ALREADY_STARTED` when this state already
    /// started Bifrost, `WYRD_SDK_409_BIFROST_CLOSED` after a successful
    /// shutdown, `WYRD_CLIENT_400_CONFIG_INVALID` for a byte budget too small
    /// to seal one message, and the catalog error for a missing credential, an
    /// undialable ingest channel, or a missing, unauthorized, or incompatible
    /// fixed observation table.
    #[pyo3(signature = (table=None, client_byte_limit_bytes=None))]
    fn start_bifrost(
        &self,
        py: Python<'_>,
        table: Option<PyTableConfig>,
        client_byte_limit_bytes: Option<usize>,
    ) -> CardPyResult<()> {
        let table = table.map(PyTableConfig::into_native);
        crate::trace::block_on(
            py,
            self.inner.start_bifrost_with_config(
                table,
                wyrd_queue::QueueConfig::with_client_byte_limit(client_byte_limit_bytes),
            ),
        )
        .map_err(WyrdPyError::from)
    }

    /// Bind the registered `"<namespace>.<name>"` table as the active table
    /// `run.bifrost.write(row)` writes, describing it first. The previous
    /// table's producer keeps draining.
    ///
    /// # Errors
    /// Raises the error of starting the Bifrost writer when none is running,
    /// `WYRD_SDK_409_BIFROST_CLOSED` after shutdown, and the server's describe
    /// error for an unknown, unauthorized, or unavailable table.
    fn use_table_by_name(&self, py: Python<'_>, table: &str) -> CardPyResult<()> {
        crate::trace::block_on(py, self.inner.use_table_by_name(table)).map_err(WyrdPyError::from)
    }

    /// Fix this state's Service release and deployment environment before
    /// its first use, then, unless `telemetry` is false, install the managed
    /// OpenTelemetry providers exporting to Wyrd.
    ///
    /// Fixing the configuration is local; installing telemetry builds the
    /// stock exporters, which make no request until the first export. The
    /// configuration is fixed before the providers install, because their
    /// Resource names the configured environment, so a failed install is
    /// fixed in code rather than retried with another `configure`.
    ///
    /// # Errors
    ///
    /// Raises `WYRD_SDK_409_STATE_CONFIG_FROZEN` once configuration is fixed
    /// by an earlier configure or first use, even after shutdown,
    /// `WYRD_CLIENT_400_CONFIG_INVALID` for an empty field or a name or
    /// version that does not match the loaded Service, and, when installing
    /// telemetry, the errors of [`Self::start_telemetry`].
    #[pyo3(signature = (*, service_name=None, service_version=None, deployment_environment=None, telemetry=true))]
    fn configure(
        &self,
        py: Python<'_>,
        service_name: Option<String>,
        service_version: Option<String>,
        deployment_environment: Option<String>,
        telemetry: bool,
    ) -> PyResult<()> {
        self.inner
            .configure(ConfigureOptions {
                service_name,
                service_version,
                deployment_environment,
            })
            .map_err(WyrdPyError::from)?;
        if telemetry {
            self.start_telemetry(py)?;
        }
        Ok(())
    }

    /// The configured deployment environment correlation tag, or `None` when
    /// none is set; reading it fixes an unconfigured state's defaults.
    #[getter]
    fn deployment_environment(&self) -> Option<&str> {
        self.inner.deployment_environment()
    }

    /// Return an `httpx.Auth` / `httpx2.Auth` that authenticates every
    /// request to Wyrd as this state's client, in this state's context.
    ///
    /// Each request carries the configured Service as its workload, the
    /// configured deployment environment, and this state's innermost active
    /// Run's subject and `run_id`, else the Service with no Run. Reading it
    /// fixes an unconfigured state's defaults and resolves its client without
    /// network IO. The flows live in `wyrd.client._http_auth.HttpAuth`.
    ///
    /// # Errors
    /// Raises the credential error when the state's client cannot resolve,
    /// and `ImportError` naming the `gateway` extra when `httpx` or `httpx2`
    /// is not installed.
    #[getter]
    fn http_auth<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client =
            PyWyrdClient::from_native(self.inner.client().map_err(WyrdPyError::from)?.clone());
        let root = self.inner.root_ref().uid.as_ref().map(CardUid::as_str);
        PyModule::import(py, "wyrd.client._http_auth")?
            .getattr("HttpAuth")?
            .call1((
                client,
                (self.token, root, self.inner.deployment_environment()),
            ))
    }

    /// Open one invocation over this state whose first view observes `alias`.
    ///
    /// Local only: no network IO, no server-side Run resource, and no Verifier
    /// execution. An `alias` resolves in the hydrated graph before the run
    /// mints its `run_id`; omitting it opens the root Service Card's view.
    ///
    /// # Errors
    ///
    /// Raises `WYRD_SDK_404_UNKNOWN_ALIAS` when `alias` is not registered in
    /// this bundle; nothing is opened.
    #[pyo3(signature = (alias=None))]
    fn run(&self, alias: Option<&str>) -> CardPyResult<PyRun> {
        let run = match alias {
            Some(alias) => self.inner.run_for_card(alias).map_err(WyrdPyError::from)?,
            None => self.inner.run(),
        };
        Ok(PyRun::new(run, self.token))
    }

    /// Export completed spans, logs, and metrics from the providers
    /// `configure` installed, then drain every producer of this state's
    /// writer without closing it.
    ///
    /// The provider flush runs first, waiting at most the OpenTelemetry SDK's
    /// default flush bound, and leaves active spans active. The native drain is
    /// attempted even when the provider flush fails. An application's own
    /// provider is never touched.
    ///
    /// # Errors
    ///
    /// Raises `WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT` or
    /// `WYRD_SDK_503_TELEMETRY_FLUSH_FAILED` when the managed provider did not
    /// flush, with any drain failure's code as `details.native_code`; otherwise
    /// `WYRD_SDK_409_BIFROST_CLOSED` after shutdown and the first producer or
    /// sink failure from the drain. A state that never started Bifrost has no
    /// writer to drain.
    fn flush(&self, py: Python<'_>) -> CardPyResult<()> {
        let telemetry = self.flush_telemetry(py);
        let native = crate::trace::block_on(py, self.inner.flush());
        TelemetryFlushFailure::settle(telemetry, native).map_err(WyrdPyError::from)
    }

    /// Drain every producer of this state's writer and close it to writes.
    ///
    /// Call this once at graceful application shutdown, not after each
    /// observation: queue admission is not a durable acknowledgement, so an
    /// abrupt exit before this returns can lose pending rows. After an ambiguous
    /// failure, retry `shutdown()` on the same state rather than replacing the
    /// writer. The providers `configure` installed are flushed first
    /// but stay installed and usable; an application's own provider is never
    /// touched. The drain is attempted even when the provider flush fails.
    ///
    /// # Errors
    ///
    /// Raises `WYRD_SDK_504_TELEMETRY_FLUSH_TIMEOUT` or
    /// `WYRD_SDK_503_TELEMETRY_FLUSH_FAILED` when the managed provider did not
    /// flush, with any drain failure's code as `details.native_code`; otherwise
    /// the first producer or sink failure from the drain.
    fn shutdown(&self, py: Python<'_>) -> CardPyResult<()> {
        let telemetry = self.flush_telemetry(py);
        let native = crate::trace::block_on(py, self.inner.shutdown());
        TelemetryFlushFailure::settle(telemetry, native).map_err(WyrdPyError::from)
    }

    /// Return the exact root `CardRef` of this bundle, independent of aliases.
    ///
    /// Reads the root reference fixed at load; no envelope, payload, or IO is
    /// touched.
    #[getter]
    fn root_ref(&self) -> CardRefPy {
        CardRefPy(self.inner.root_ref().clone())
    }

    /// Return the persistent root Service envelope without reading payloads.
    ///
    /// # Errors
    ///
    /// Returns an invalid-state error if the validated root envelope is absent.
    #[getter]
    fn service(&self, py: Python<'_>) -> CardPyResult<Py<PyCardEnvelope>> {
        // The index invariant guarantees the root envelope exists after load.
        self.envelopes
            .get(&self.inner.root_ref().to_string())
            .map(|v| v.clone_ref(py))
            .ok_or_else(|| {
                WyrdPyError::from(WyrdError::SdkInvalidStateBundle {
                    message: "root envelope is missing".to_owned(),
                    details: serde_json::json!({"card_ref": self.inner.root_ref()}),
                })
            })
    }

    /// Persisted aliases in stable order.
    ///
    /// # Errors
    ///
    /// Returns a stable SDK allocation error if Python cannot allocate the
    /// result tuple.
    #[getter]
    fn aliases(&self, py: Python<'_>) -> CardPyResult<Py<PyAny>> {
        let aliases = self.inner.aliases().map(str::to_owned).collect::<Vec<_>>();
        Ok(PyTuple::new(py, aliases)?.unbind().into_any())
    }

    /// Return a complete envelope selected by alias.
    ///
    /// # Errors
    ///
    /// Returns unknown-alias or invalid-state errors when the alias cannot be
    /// resolved to its persistent envelope.
    fn card(&self, py: Python<'_>, alias: &str) -> CardPyResult<Py<PyCardEnvelope>> {
        envelope_inner(&self.inner, &self.envelopes, py, alias, None)
    }
    /// Return the hydrated Card selected by alias in its kind's holder.
    ///
    /// Agents, Prompts, Models and Data return the holders their typed
    /// accessors return; every other kind returns its `CardEnvelope`. A local
    /// read of already hydrated holders that performs no IO.
    ///
    /// # Errors
    ///
    /// Returns unknown-alias or invalid-state errors.
    fn get(&self, py: Python<'_>, alias: &str) -> CardPyResult<Py<PyAny>> {
        Ok(match self.inner.card_ref(alias)?.kind {
            CardKind::Agent => self.agent(py, alias)?.into_any(),
            CardKind::Prompt => self.prompt(py, alias)?.into_any(),
            CardKind::Model => self.model(py, alias)?.into_any(),
            CardKind::Data => self.data(py, alias)?.into_any(),
            _ => self.card(py, alias)?.into_any(),
        })
    }
    /// Return the hydrated Card selected by alias, exactly as `get` does.
    ///
    /// # Errors
    ///
    /// Returns unknown-alias or invalid-state errors.
    fn __getitem__(&self, py: Python<'_>, alias: &str) -> CardPyResult<Py<PyAny>> {
        self.get(py, alias)
    }
    /// Return an exact `CardRef` selected by alias.
    ///
    /// # Errors
    ///
    /// Returns an unknown-alias error when the persisted alias is absent.
    fn card_ref(&self, alias: &str) -> CardPyResult<CardRefPy> {
        Ok(CardRefPy(self.inner.card_ref(alias)?.clone()))
    }
    /// Return the eagerly loaded Model holder selected by alias.
    ///
    /// # Errors
    ///
    /// Returns unknown-alias, kind-mismatch, or invalid-state errors.
    fn model(&self, py: Python<'_>, alias: &str) -> CardPyResult<Py<ModelCard>> {
        typed_model(py, &self.inner, alias, &self.models)
    }
    /// Return the eagerly loaded Data holder selected by alias.
    ///
    /// # Errors
    ///
    /// Returns unknown-alias, kind-mismatch, or invalid-state errors.
    fn data(&self, py: Python<'_>, alias: &str) -> CardPyResult<Py<DataCard>> {
        typed_data(py, &self.inner, alias, &self.data)
    }
    /// Return the hydrated Agent holder selected by alias.
    ///
    /// # Errors
    ///
    /// Returns unknown-alias, kind-mismatch, or invalid-state errors.
    fn agent(&self, py: Python<'_>, alias: &str) -> CardPyResult<Py<PyAgentCard>> {
        typed_agent(py, &self.inner, alias, &self.agents)
    }
    /// Return the hydrated Prompt holder selected by alias.
    ///
    /// # Errors
    ///
    /// Returns unknown-alias, kind-mismatch, or invalid-state errors.
    fn prompt(&self, py: Python<'_>, alias: &str) -> CardPyResult<Py<PromptCard>> {
        typed_prompt(py, &self.inner, alias, &self.prompts)
    }
    /// Return the persistent kind-checked Verifier envelope without payload reads.
    ///
    /// Mirrors `WyrdState::verifier` but returns the envelope: one accessor
    /// covers every Verifier, whose building blocks (`inputs`, `steps`,
    /// `requirements`, `decide`, `context_capture`) live under `spec`.
    ///
    /// # Errors
    ///
    /// Returns unknown-alias, kind-mismatch, or invalid-state errors.
    fn verifier(&self, py: Python<'_>, alias: &str) -> CardPyResult<Py<PyCardEnvelope>> {
        envelope_inner(
            &self.inner,
            &self.envelopes,
            py,
            alias,
            Some(CardKind::Verifier),
        )
    }

    /// Visit every retained Python holder for cyclic garbage collection.
    ///
    /// # Errors
    ///
    /// Returns the visitor's [`PyTraverseError`] as soon as a visit fails.
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        for value in self.envelopes.values() {
            visit.call(value)?;
        }
        for value in self.agents.values() {
            visit.call(value)?;
        }
        for value in self.prompts.values() {
            visit.call(value)?;
        }
        for value in self.models.values() {
            visit.call(value)?;
        }
        for value in self.data.values() {
            visit.call(value)?;
        }
        if let Some(provider) = self.telemetry.get() {
            visit.call(provider)?;
        }
        Ok(())
    }

    /// Break every retained Python reference before cyclic collection.
    fn __clear__(&mut self) {
        self.envelopes.clear();
        self.agents.clear();
        self.prompts.clear();
        self.models.clear();
        self.data.clear();
        self.telemetry.take();
    }
}

impl PyWyrdState {
    /// Hydrate every Python holder of a loaded native state and publish it.
    ///
    /// # Errors
    ///
    /// Returns the mapping, Card-kind, trust, loader, and Python allocation
    /// errors `from_path` documents; nothing is published on failure.
    fn hydrated(
        py: Python<'_>,
        inner: WyrdState,
        interfaces: Option<&Bound<'_, PyMapping>>,
        load_kwargs: Option<&Bound<'_, PyMapping>>,
        trusted_artifact_hashes: Option<&Bound<'_, PyMapping>>,
    ) -> CardPyResult<Self> {
        let config = PythonStateHydrator::normalize_config(
            py,
            &inner,
            interfaces,
            load_kwargs,
            trusted_artifact_hashes,
        )?;
        let hydrated = PythonStateHydrator::new(&inner, config).hydrate(py)?;
        Ok(Self {
            inner,
            envelopes: hydrated.envelopes,
            agents: hydrated.agents,
            prompts: hydrated.prompts,
            models: hydrated.models,
            data: hydrated.data,
            telemetry: OnceLock::new(),
            telemetry_setup: Mutex::new(()),
            token: NEXT_STATE_TOKEN.fetch_add(1, Ordering::Relaxed),
        })
    }

    /// Flush completed telemetry from the providers `configure` installed.
    ///
    /// Calls the managed handle's `force_flush`, which waits at most the SDK's
    /// default flush bound even when the stock processor ignores it. A
    /// `False` result or `TimeoutError` is a timeout; any other exception is a
    /// failure described only by its type name, never its message. Returns
    /// `None` when no managed provider exists or the flush succeeded.
    fn flush_telemetry(&self, py: Python<'_>) -> Option<TelemetryFlushFailure> {
        let provider = self.telemetry.get()?;
        match provider.call_method0(py, "force_flush") {
            Ok(flushed) if flushed.is_truthy(py).unwrap_or(false) => None,
            Ok(_) => Some(TelemetryFlushFailure::timeout("force_flush returned false")),
            Err(error) => {
                let cause = error
                    .get_type(py)
                    .qualname()
                    .map_or_else(|_| "exception".to_owned(), |name| name.to_string());
                Some(if error.is_instance_of::<PyTimeoutError>(py) {
                    TelemetryFlushFailure::timeout(cause)
                } else {
                    TelemetryFlushFailure::failed(cause)
                })
            }
        }
    }
}

/// Resolve an envelope by alias and optionally enforce its kind.
///
/// # Errors
///
/// Returns unknown-alias, kind-mismatch, or invalid-state errors.
fn envelope_inner(
    state: &WyrdState,
    envelopes: &BTreeMap<String, Py<PyCardEnvelope>>,
    py: Python<'_>,
    alias: &str,
    expected: Option<CardKind>,
) -> CardPyResult<Py<PyCardEnvelope>> {
    let reference = state.card_ref(alias)?;
    if let Some(expected) = expected {
        require_kind(alias, reference, &expected)?;
    }
    envelopes
        .get(&reference.to_string())
        .map(|v| v.clone_ref(py))
        .ok_or_else(|| {
            WyrdPyError::from(WyrdError::SdkInvalidStateBundle {
                message: "Card envelope is missing".to_owned(),
                details: serde_json::json!({"alias": alias, "card_ref": reference}),
            })
        })
}

/// Resolve the persistent Model holder for an alias.
///
/// # Errors
///
/// Returns unknown-alias, kind-mismatch, or missing-holder errors.
fn typed_model(
    py: Python<'_>,
    state: &WyrdState,
    alias: &str,
    values: &BTreeMap<String, Py<ModelCard>>,
) -> CardPyResult<Py<ModelCard>> {
    typed_holder_impl(py, state, alias, &CardKind::Model, values)
}
/// Resolve the persistent Data holder for an alias.
///
/// # Errors
///
/// Returns unknown-alias, kind-mismatch, or missing-holder errors.
fn typed_data(
    py: Python<'_>,
    state: &WyrdState,
    alias: &str,
    values: &BTreeMap<String, Py<DataCard>>,
) -> CardPyResult<Py<DataCard>> {
    typed_holder_impl(py, state, alias, &CardKind::Data, values)
}
/// Resolve the persistent Agent holder for an alias.
///
/// # Errors
///
/// Returns unknown-alias, kind-mismatch, or missing-holder errors.
fn typed_agent(
    py: Python<'_>,
    state: &WyrdState,
    alias: &str,
    values: &BTreeMap<String, Py<PyAgentCard>>,
) -> CardPyResult<Py<PyAgentCard>> {
    typed_holder_impl(py, state, alias, &CardKind::Agent, values)
}
/// Resolve the persistent Prompt holder for an alias.
///
/// # Errors
///
/// Returns unknown-alias, kind-mismatch, or missing-holder errors.
fn typed_prompt(
    py: Python<'_>,
    state: &WyrdState,
    alias: &str,
    values: &BTreeMap<String, Py<PromptCard>>,
) -> CardPyResult<Py<PromptCard>> {
    typed_holder_impl(py, state, alias, &CardKind::Prompt, values)
}

/// Look up a typed holder by exact `CardRef` after validating its kind.
///
/// # Errors
///
/// Returns unknown-alias, kind-mismatch, or invalid-state errors.
fn typed_holder_impl<T>(
    py: Python<'_>,
    state: &WyrdState,
    alias: &str,
    expected: &CardKind,
    values: &BTreeMap<String, Py<T>>,
) -> CardPyResult<Py<T>> {
    let reference = state.card_ref(alias)?;
    require_kind(alias, reference, expected)?;
    values
        .get(&reference.to_string())
        .map(|v| v.clone_ref(py))
        .ok_or_else(|| {
            WyrdPyError::from(WyrdError::SdkInvalidStateBundle {
                message: "typed Card holder is missing".to_owned(),
                details: serde_json::json!({"alias": alias, "card_ref": reference}),
            })
        })
}

/// Builds envelopes for registry reads, which belong to no hydrated graph.
impl PyCardEnvelope {
    /// Project one server-read Card, deriving its exact reference from the
    /// envelope's resolved metadata; the envelope carries no aliases.
    ///
    /// # Errors
    ///
    /// Returns a validation error when the server Card has no resolved
    /// version pin.
    #[cfg(feature = "testing")]
    pub(crate) fn from_registry_card(card: Card) -> CardPyResult<Self> {
        let version = card.metadata.resolved_pin().cloned().ok_or_else(|| {
            WyrdPyError::validation("server Card response requires a resolved version")
        })?;
        let card_ref = CardRef {
            kind: card.kind.clone(),
            name: card.metadata.name.clone(),
            version,
            uid: card.metadata.uid.clone(),
        };
        Ok(Self {
            card: Arc::new(card),
            card_ref,
            aliases: Vec::new(),
        })
    }
}

#[pymethods]
impl PyCardEnvelope {
    /// Return the exact versioned Card identity.
    #[getter]
    fn card_ref(&self) -> CardRefPy {
        CardRefPy(self.card_ref.clone())
    }
    /// Return the stable aliases for this Card in stable order.
    ///
    /// A hydrated `WyrdState` envelope carries the nonempty alias list it
    /// validated during construction; a registry `Cards.get` envelope belongs
    /// to no graph and returns an empty tuple. The tuple owns its Python
    /// strings and this accessor performs no payload or IO read.
    ///
    /// # Errors
    ///
    /// Returns a stable allocation error containing the exact `CardRef`.
    #[getter]
    fn aliases(&self, py: Python<'_>) -> CardPyResult<Py<PyAny>> {
        PyTuple::new(py, &self.aliases)
            .map(|tuple| tuple.unbind().into_any())
            .map_err(|_| WyrdPyError::from(WyrdError::SdkRuntimeHydrationFailed {
                message: "Python envelope alias tuple allocation failed".to_owned(),
                details: serde_json::json!({"card_ref": self.card_ref, "stage": "python_allocation", "reason": "alias tuple allocation failed"}),
            }))
    }
    /// Return the retained Card kind.
    #[getter]
    fn kind(&self) -> Kind {
        Kind::from_card_kind(&self.card.kind)
    }
    /// Return owned JSON-compatible metadata from the retained envelope.
    ///
    /// # Errors
    ///
    /// Returns serialization or Python conversion errors; no network or payload
    /// read occurs.
    #[getter]
    fn metadata(&self, py: Python<'_>) -> CardPyResult<Py<PyAny>> {
        json_to_py(py, &serde_json::to_value(&self.card.metadata)?)
    }
    /// Return owned JSON-compatible Card spec from the retained envelope.
    ///
    /// # Errors
    ///
    /// Returns serialization or Python conversion errors.
    #[getter]
    fn spec(&self, py: Python<'_>) -> CardPyResult<Py<PyAny>> {
        json_to_py(py, &serde_json::to_value(&self.card.spec)?)
    }
    /// Return owned JSON-compatible server relationships from the envelope.
    ///
    /// # Errors
    ///
    /// Returns serialization or Python conversion errors.
    #[getter]
    fn relationships(&self, py: Python<'_>) -> CardPyResult<Py<PyAny>> {
        json_to_py(py, &serde_json::to_value(&self.card.relationships)?)
    }
    /// Return owned JSON-compatible server status, if present.
    ///
    /// # Errors
    ///
    /// Returns serialization or Python conversion errors.
    #[getter]
    fn status(&self, py: Python<'_>) -> CardPyResult<Option<Py<PyAny>>> {
        self.card
            .status
            .as_ref()
            .map(|value| json_to_py(py, &serde_json::to_value(value)?))
            .transpose()
    }
    /// Return the complete retained Card envelope as an owned mapping.
    ///
    /// # Errors
    ///
    /// Returns serialization or Python conversion errors.
    fn model_dump(&self, py: Python<'_>) -> CardPyResult<Py<PyAny>> {
        json_to_py(py, &serde_json::to_value(&self.card)?)
    }
    /// Serialize the complete retained Card envelope as JSON.
    ///
    /// # Errors
    ///
    /// Returns the serializer error when the envelope cannot be represented.
    fn model_dump_json(&self) -> CardPyResult<String> {
        Ok(serde_json::to_string(&self.card)?)
    }
}

/// Convert validated JSON into a newly allocated Python object.
///
/// # Errors
///
/// Returns a stable Python conversion error when allocation or conversion fails.
fn json_to_py(py: Python<'_>, value: &Value) -> CardPyResult<Py<PyAny>> {
    wyrd_utils::py::json_to_pyobject(py, value).map_err(Into::into)
}

/// Enforce that an alias resolves to the expected Card kind.
///
/// # Errors
///
/// Returns a stable Card-kind mismatch error when kinds differ.
fn require_kind(alias: &str, card_ref: &CardRef, expected: &CardKind) -> CardPyResult<()> {
    if &card_ref.kind != expected {
        return Err(WyrdPyError::from(WyrdError::SdkCardKindMismatch {
            message: format!("alias `{alias}` is not a {} Card", expected.wire_name()),
            details: serde_json::json!({"alias": alias, "expected_kind": expected.wire_name(), "actual_kind": card_ref.kind.wire_name(), "card_ref": card_ref}),
        }));
    }
    Ok(())
}

/// Extract string-keyed entries from a Python mapping without retaining borrows.
///
/// # Errors
///
/// Returns Python extraction or iteration errors for malformed mappings.
fn mapping_items<'py>(
    mapping: &'py Bound<'py, PyMapping>,
) -> CardPyResult<Vec<(String, Bound<'py, PyAny>)>> {
    let items = mapping.call_method0("items")?;
    items
        .try_iter()?
        .map(|item| {
            let item = item?;
            let tuple = item.cast::<PyTuple>()?;
            Ok((tuple.get_item(0)?.extract()?, tuple.get_item(1)?))
        })
        .collect::<Result<Vec<_>, PyErr>>()
        .map_err(Into::into)
}

/// Normalize loader mappings by exact `CardRef` identity and reject conflicts.
///
/// # Errors
///
/// Returns mapping, alias, kind, conversion, or conflicting-alias errors.
fn parse_load_config(
    py: Python<'_>,
    state: &WyrdState,
    interfaces: Option<&Bound<'_, PyMapping>>,
    load_kwargs: Option<&Bound<'_, PyMapping>>,
    trusted_artifact_hashes: Option<&Bound<'_, PyMapping>>,
) -> CardPyResult<PythonLoadConfig> {
    let mut config = PythonLoadConfig {
        interfaces: BTreeMap::new(),
        load_kwargs: BTreeMap::new(),
        trusted_artifact_hashes: BTreeMap::new(),
    };
    if let Some(mapping) = interfaces {
        for (alias, value) in mapping_items(mapping)? {
            let reference = state.card_ref(&alias)?;
            require_model_data(&alias, reference)?;
            let key = reference.to_string();
            if let Some(existing) = config.interfaces.get(&key)
                && !existing.bind(py).is(&value)
            {
                return Err(WyrdPyError::from(WyrdError::SdkRuntimeHydrationFailed {
                    message: "conflicting interface overrides for one Card".to_owned(),
                    details: serde_json::json!({"alias": alias, "card_ref": reference, "stage": "interface", "reason": "aliases resolving to one Card must use the identical interface object"}),
                }));
            }
            config.interfaces.insert(key, value.unbind());
        }
    }
    if let Some(mapping) = load_kwargs {
        for (alias, value) in mapping_items(mapping)? {
            let reference = state.card_ref(&alias)?;
            require_model_data(&alias, reference)?;
            let normalized = normalize_load_kwargs_value(py, state, &alias, reference, &value)?;
            let normalized_json = wyrd_utils::py::pyobject_to_json(normalized.bind(py))?;
            let key = reference.to_string();
            if let Some(existing) = config.load_kwargs.get(&key) {
                let existing_json = wyrd_utils::py::pyobject_to_json(existing.bind(py))?;
                if existing_json != normalized_json {
                    return Err(WyrdPyError::from(WyrdError::SdkRuntimeHydrationFailed {
                        message: "conflicting loader kwargs for one Card".to_owned(),
                        details: serde_json::json!({"alias": alias, "card_ref": reference, "stage": "interface", "reason": "aliases resolving to one Card must use equivalent loader kwargs"}),
                    }));
                }
            }
            config.load_kwargs.insert(key, normalized.into_any());
        }
    }
    if let Some(mapping) = trusted_artifact_hashes {
        for (alias, value) in mapping_items(mapping)? {
            let reference = state.card_ref(&alias)?;
            require_model_data(&alias, reference)?;
            let expected = value.extract::<String>().map_err(|_| {
                runtime_hydration_error(
                    state,
                    &reference.to_string(),
                    "artifact_trust",
                    "trusted artifact manifest hash must be a string",
                )
            })?;
            let key = reference.to_string();
            if let Some(existing) = config.trusted_artifact_hashes.get(&key)
                && existing != &expected
            {
                return Err(runtime_hydration_error(
                    state,
                    &key,
                    "artifact_trust",
                    "aliases resolving to one Card must use the identical trusted artifact manifest hash",
                ));
            }
            config.trusted_artifact_hashes.insert(key, expected);
        }
    }
    Ok(config)
}

/// Normalize one loader argument value to a real Python dictionary.
///
/// Typed `ModelLoadArgs` and `DataLoadArgs` use their `to_dict` methods,
/// ordinary mapping implementations are materialized through Python's
/// `dict` constructor, and dictionaries are retained directly. Unsupported
/// values are rejected with the stable runtime-hydration error before any
/// holder loading begins.
///
/// # Errors
///
/// Returns a stable runtime-hydration error when the value is not a supported
/// loader-argument shape or cannot be converted to a dictionary; Python
/// conversion errors are intentionally not exposed as traceback text.
fn normalize_load_kwargs_value<'py>(
    py: Python<'py>,
    state: &WyrdState,
    alias: &str,
    reference: &CardRef,
    value: &Bound<'py, PyAny>,
) -> CardPyResult<Py<PyDict>> {
    let conversion_error = || {
        runtime_hydration_error(
            state,
            &reference.to_string(),
            "interface",
            "loader kwargs conversion failed",
        )
    };
    let converted = if value.is_instance_of::<PyDict>() {
        value
            .cast::<PyDict>()
            .cloned()
            .map(Bound::into_any)
            .map_err(|_| conversion_error())?
    } else if value.is_instance_of::<PyModelLoadArgs>() || value.is_instance_of::<PyDataLoadArgs>()
    {
        value
            .call_method0("to_dict")
            .map_err(|_| conversion_error())?
    } else if value.is_instance_of::<PyMapping>() {
        py.import("builtins")
            .and_then(|builtins| builtins.getattr("dict"))
            .and_then(|dict| dict.call1((value,)))
            .map_err(|_| conversion_error())?
    } else {
        return Err(WyrdPyError::from(WyrdError::SdkRuntimeHydrationFailed {
            message: "unsupported loader kwargs value".to_owned(),
            details: serde_json::json!({
                "alias": alias,
                "card_ref": reference,
                "stage": "interface",
                "reason": "loader kwargs must be a dict, ModelLoadArgs, DataLoadArgs, or Mapping",
            }),
        }));
    };

    converted
        .cast::<PyDict>()
        .cloned()
        .map(Bound::unbind)
        .map_err(|_| conversion_error())
}

/// Require a loader override to target a Model or Data Card.
///
/// # Errors
///
/// Returns a stable Card-kind mismatch error for other kinds.
fn require_model_data(alias: &str, reference: &CardRef) -> CardPyResult<()> {
    if !matches!(reference.kind, CardKind::Model | CardKind::Data) {
        return Err(WyrdPyError::from(WyrdError::SdkCardKindMismatch {
            message: format!("loader alias `{alias}` must select Model or Data"),
            details: serde_json::json!({"alias": alias, "card_ref": reference, "expected_kind": "Model|Data", "actual_kind": reference.kind.wire_name()}),
        }));
    }
    Ok(())
}

/// Build the redacted runtime-hydration error for one validated exact `CardRef`.
///
/// `key` must identify an indexed Card and `reason` is deliberately a static,
/// caller-selected phrase; arbitrary Python exceptions are never stringified.
/// The first persisted alias is used for stable diagnostics.
///
fn runtime_hydration_error(
    state: &WyrdState,
    key: &str,
    stage_name: &str,
    reason: &'static str,
) -> WyrdPyError {
    let card_ref = match state.card_ref_by_key(key) {
        Ok(card_ref) => card_ref.clone(),
        Err(error) => return WyrdPyError::from(error),
    };
    let alias = match primary_alias(state, key) {
        Ok(alias) => alias,
        Err(error) => return error,
    };
    WyrdPyError::from(WyrdError::SdkRuntimeHydrationFailed {
        message: format!("runtime hydration failed at {stage_name}"),
        details: serde_json::json!({"alias": alias, "card_ref": card_ref, "stage": stage_name, "reason": reason}),
    })
}

/// Build a runtime-hydration error while retaining a safe textual Python cause.
///
/// The stable Wyrd details remain unchanged; the cause is attached only when
/// the error crosses back into Python, so Rust state and logs never retain a
/// Python-owned exception.
fn runtime_hydration_error_with_cause(
    state: &WyrdState,
    key: &str,
    stage_name: &str,
    reason: &'static str,
    cause: impl Into<String>,
) -> WyrdPyError {
    let base = runtime_hydration_error(state, key, stage_name, reason);
    let cause = cause.into();
    match base {
        WyrdPyError::Spec(error) => WyrdPyError::spec_with_cause(error, cause),
        other => other,
    }
}

/// Return the first persisted alias for a validated exact `CardRef`.
///
/// Aliases are already sorted during native bundle assembly, so this is a
/// deterministic identity label and performs no filesystem or registry work.
///
/// # Errors
///
/// Returns an invalid-state error when the key is absent or has no aliases.
fn primary_alias<'a>(state: &'a WyrdState, key: &str) -> CardPyResult<&'a str> {
    state
        .aliases_by_key(key)?
        .first()
        .map(String::as_str)
        .ok_or_else(|| {
            WyrdPyError::from(WyrdError::SdkInvalidStateBundle {
                message: "Card has no stable primary alias".to_owned(),
                details: serde_json::json!({"card_ref": key}),
            })
        })
}

/// Report missing verified artifacts without touching the filesystem.
///
/// The returned stable error includes the exact primary alias, `card_ref`,
/// `stage: artifact_load`, and a safe redacted reason.
///
/// # Errors
///
/// This helper returns the stable invalid-state error if the validated Card
/// key or primary alias is absent; it performs no filesystem read.
fn missing_runtime_artifacts(state: &WyrdState, key: &str) -> WyrdPyError {
    runtime_hydration_error(
        state,
        key,
        "artifact_load",
        "verified artifact directory is missing",
    )
}

/// Allocate one immutable Python envelope for each exact `CardRef`.
///
/// # Errors
///
/// Returns invalid-state or Python-allocation errors.
impl PythonStateHydrator<'_> {
    /// Allocate immutable envelope projections for every exact `CardRef`.
    ///
    /// # Errors
    ///
    /// Returns invalid-state or Python-allocation errors.
    fn hydrate_envelopes(
        &self,
        py: Python<'_>,
    ) -> CardPyResult<BTreeMap<String, Py<PyCardEnvelope>>> {
        let state = self.state;
        let mut values = BTreeMap::new();
        for (key, card) in state.cards() {
            let card_ref = state.card_ref_by_key(key)?.clone();
            let aliases = state.aliases_by_key(key)?.to_vec();
            if aliases.is_empty() {
                return Err(WyrdPyError::from(WyrdError::SdkInvalidStateBundle {
                    message: "Card has no stable alias".to_owned(),
                    details: serde_json::json!({"card_ref": card_ref}),
                }));
            }
            values.insert(
                key.to_owned(),
                Py::new(
                    py,
                    PyCardEnvelope {
                        card: Arc::clone(card),
                        card_ref,
                        aliases,
                    },
                )
                .map_err(|_| {
                    runtime_hydration_error(
                        state,
                        key,
                        "python_allocation",
                        "Python envelope allocation failed",
                    )
                })?,
            );
        }
        Ok(values)
    }
}

/// Construct and hydrate each exact Prompt Card once.
///
/// # Errors
///
/// Returns prompt conversion, hydration, or Python-allocation errors.
impl PythonStateHydrator<'_> {
    /// Construct and hydrate every exact Prompt holder.
    ///
    /// # Errors
    ///
    /// Returns prompt conversion, hydration, or allocation errors.
    fn hydrate_prompts(&self, py: Python<'_>) -> CardPyResult<BTreeMap<String, Py<PromptCard>>> {
        let state = self.state;
        let mut values = BTreeMap::new();
        for (key, envelope) in state.cards_of_kind(CardKind::Prompt) {
            let mut card = PromptCard::from_card(Card::clone(envelope)).map_err(|_| {
                runtime_hydration_error(state, key, "prompt", "prompt holder construction failed")
            })?;
            card.hydrate_prompt(py).map_err(|_| {
                runtime_hydration_error(state, key, "prompt", "prompt hydration failed")
            })?;
            values.insert(
                key.to_owned(),
                Py::new(py, card).map_err(|_| {
                    runtime_hydration_error(
                        state,
                        key,
                        "python_allocation",
                        "Python holder allocation failed",
                    )
                })?,
            );
        }
        Ok(values)
    }
}

/// Construct each exact Agent Card and attach the Prompt Card it pins.
///
/// # Errors
///
/// Returns agent conversion, prompt resolution, or Python-allocation errors.
impl PythonStateHydrator<'_> {
    /// Construct every exact Agent holder and attach the already hydrated
    /// Prompt holder its declared Prompt reference names, so
    /// `agent.prompt()` and an explicit Prompt alias share one holder.
    ///
    /// # Errors
    ///
    /// Returns agent conversion, prompt resolution, or allocation errors.
    fn hydrate_agents(
        &self,
        py: Python<'_>,
        prompts: &BTreeMap<String, Py<PromptCard>>,
    ) -> CardPyResult<BTreeMap<String, Py<PyAgentCard>>> {
        let state = self.state;
        let mut values = BTreeMap::new();
        for (key, envelope) in state.cards_of_kind(CardKind::Agent) {
            let mut card = PyAgentCard::from_card(py, Card::clone(envelope)).map_err(|_| {
                runtime_hydration_error(state, key, "prompt", "agent holder construction failed")
            })?;
            let prompt_key = state
                .agent(primary_alias(state, key)?)?
                .prompt_ref()
                .to_string();
            let prompt = prompts.get(&prompt_key).ok_or_else(|| {
                runtime_hydration_error(state, key, "prompt", "agent prompt holder is missing")
            })?;
            card.attach_prompt_card(prompt.clone_ref(py));
            values.insert(
                key.to_owned(),
                Py::new(py, card).map_err(|_| {
                    runtime_hydration_error(
                        state,
                        key,
                        "python_allocation",
                        "Python holder allocation failed",
                    )
                })?,
            );
        }
        Ok(values)
    }
}

/// Construct and eagerly load each exact Model Card from keyed artifacts.
///
/// # Errors
///
/// Returns interface, artifact, loader, state, or Python-allocation errors.
impl PythonStateHydrator<'_> {
    /// Construct and eagerly load every exact Model holder.
    ///
    /// # Errors
    ///
    /// Returns interface, artifact, loader, state, or Python-allocation errors.
    fn hydrate_models(&self, py: Python<'_>) -> CardPyResult<BTreeMap<String, Py<ModelCard>>> {
        let state = self.state;
        let config = &self.config;
        let mut values = BTreeMap::new();
        for (key, envelope) in state.cards_of_kind(CardKind::Model) {
            let mut card = ModelCard::from_card(Card::clone(envelope)).map_err(|_| {
                runtime_hydration_error(state, key, "interface", "model holder construction failed")
            })?;
            let interface = config.interfaces.get(key).map(|value| value.bind(py));
            card.hydrate_interface(py, interface).map_err(|_| {
                runtime_hydration_error(state, key, "interface", "model interface hydration failed")
            })?;
            let artifact_dir = state
                .artifact_dir_by_key(key)?
                .map(PathBuf::from)
                .ok_or_else(|| missing_runtime_artifacts(state, key))?;
            card.load(
                py,
                artifact_dir,
                config.load_kwargs.get(key).map(|value| value.bind(py)),
            )
            .map_err(|error| {
                runtime_hydration_error_with_cause(
                    state,
                    key,
                    "artifact_load",
                    "model artifact load failed",
                    error.to_string(),
                )
            })?;
            values.insert(
                key.to_owned(),
                Py::new(py, card).map_err(|_| {
                    runtime_hydration_error(
                        state,
                        key,
                        "python_allocation",
                        "Python holder allocation failed",
                    )
                })?,
            );
        }
        Ok(values)
    }
}

/// Construct and eagerly load each exact Data Card from keyed artifacts.
///
/// # Errors
///
/// Returns interface, artifact, loader, state, or Python-allocation errors.
impl PythonStateHydrator<'_> {
    /// Construct and eagerly load every exact Data holder.
    ///
    /// # Errors
    ///
    /// Returns interface, artifact, loader, state, or Python-allocation errors.
    fn hydrate_data(&self, py: Python<'_>) -> CardPyResult<BTreeMap<String, Py<DataCard>>> {
        let state = self.state;
        let config = &self.config;
        let mut values = BTreeMap::new();
        for (key, envelope) in state.cards_of_kind(CardKind::Data) {
            let mut card = DataCard::from_card(Card::clone(envelope)).map_err(|_| {
                runtime_hydration_error(state, key, "interface", "data holder construction failed")
            })?;
            let interface = config.interfaces.get(key).map(|value| value.bind(py));
            card.hydrate_interface(py, interface).map_err(|_| {
                runtime_hydration_error(state, key, "interface", "data interface hydration failed")
            })?;
            let artifact_dir = state
                .artifact_dir_by_key(key)?
                .map(PathBuf::from)
                .ok_or_else(|| missing_runtime_artifacts(state, key))?;
            card.load(
                py,
                artifact_dir,
                config.load_kwargs.get(key).map(|value| value.bind(py)),
            )
            .map_err(|error| {
                runtime_hydration_error_with_cause(
                    state,
                    key,
                    "artifact_load",
                    "data artifact load failed",
                    error.to_string(),
                )
            })?;
            values.insert(
                key.to_owned(),
                Py::new(py, card).map_err(|_| {
                    runtime_hydration_error(
                        state,
                        key,
                        "python_allocation",
                        "Python holder allocation failed",
                    )
                })?,
            );
        }
        Ok(values)
    }
}

/// Python version bump used by declaration.
#[pyclass(module = "wyrd.cards", name = "VersionBump", eq, from_py_object)]
#[derive(Clone, PartialEq)]
pub struct PyVersionBump {
    /// Native version intent forwarded unchanged to the shared declaration workflow.
    native: VersionBump,
}

impl PyVersionBump {
    /// Returns an owned copy of the native bump for one declaration call.
    fn as_native(&self) -> VersionBump {
        self.native.clone()
    }
}

#[pymethods]
impl PyVersionBump {
    /// Major version bump constant.
    #[classattr]
    #[pyo3(name = "Major")]
    fn major() -> Self {
        Self {
            native: VersionBump::Major,
        }
    }

    /// Minor version bump constant.
    #[classattr]
    #[pyo3(name = "Minor")]
    fn minor() -> Self {
        Self {
            native: VersionBump::Minor,
        }
    }

    /// Patch version bump constant.
    #[classattr]
    #[pyo3(name = "Patch")]
    fn patch() -> Self {
        Self {
            native: VersionBump::Patch,
        }
    }

    /// Create a pre-release bump.
    ///
    /// The identifier is appended as the semantic-version pre-release token.
    #[staticmethod]
    fn pre(identifier: String) -> Self {
        Self {
            native: VersionBump::Pre { identifier },
        }
    }

    /// Create a build-metadata bump.
    ///
    /// The metadata is appended as the semantic-version build token.
    #[staticmethod]
    fn build(metadata: String) -> Self {
        Self {
            native: VersionBump::Build { metadata },
        }
    }

    /// Create a pre-release and build-metadata bump.
    #[staticmethod]
    fn pre_build(pre: String, build: String) -> Self {
        Self {
            native: VersionBump::PreBuild { pre, build },
        }
    }
}

/// Typed Python options passed to `DataCard` interface `save` calls.
#[pyclass(module = "wyrd.cards", name = "DataSaveArgs")]
pub struct PyDataSaveArgs {
    /// Normalized option dictionary handed verbatim to the interface call;
    /// stored as `Py` so it outlives any single GIL borrow.
    values: Py<PyDict>,
}

/// Typed Python options passed to `ModelCard` interface `save` calls.
#[pyclass(module = "wyrd.cards", name = "ModelSaveArgs")]
pub struct PyModelSaveArgs {
    /// Normalized option dictionary handed verbatim to the interface call;
    /// stored as `Py` so it outlives any single GIL borrow.
    values: Py<PyDict>,
}

/// Typed Python options passed to `DataCard` interface `load` calls.
#[pyclass(module = "wyrd.cards", name = "DataLoadArgs")]
pub struct PyDataLoadArgs {
    /// Normalized option dictionary handed verbatim to the interface call;
    /// stored as `Py` so it outlives any single GIL borrow.
    values: Py<PyDict>,
}

/// Typed Python options passed to `ModelCard` interface `load` calls.
#[pyclass(module = "wyrd.cards", name = "ModelLoadArgs")]
pub struct PyModelLoadArgs {
    /// Normalized option dictionary handed verbatim to the interface call;
    /// stored as `Py` so it outlives any single GIL borrow.
    values: Py<PyDict>,
}

/// Copies caller options into a fresh dictionary shared by every option type.
///
/// Any mapping-like `values` is converted through `dict(...)`; the optional
/// `boolean` pair is written last so an explicit keyword wins over the same key
/// in `values`. The caller's object is never mutated.
///
/// # Errors
///
/// Returns the Python error raised when `values` cannot be converted to a
/// dictionary or an item cannot be inserted.
fn option_values(
    py: Python<'_>,
    values: Option<&Bound<'_, PyAny>>,
    boolean: Option<(&str, bool)>,
) -> CardPyResult<Py<PyDict>> {
    let result = PyDict::new(py);
    if let Some(values) = values {
        let values = if values.is_instance_of::<PyDict>() {
            values.clone()
        } else {
            py.import("builtins")?.getattr("dict")?.call1((values,))?
        };
        let values = values.cast::<PyDict>()?;
        for (key, value) in values.iter() {
            result.set_item(key, value)?;
        }
    }
    if let Some((key, value)) = boolean {
        result.set_item(key, value)?;
    }
    Ok(result.unbind())
}

/// Generates the shared `__new__` and `to_dict` Python methods for option
/// types whose constructor takes only `values`.
macro_rules! option_methods {
    ($type:ty) => {
        #[pymethods]
        impl $type {
            /// Create typed interface options from JSON-compatible values.
            ///
            /// # Errors
            ///
            /// Returns a stable SDK error when `values` cannot be converted by Python
            /// `dict()` or copied into the options dictionary.
            #[new]
            #[pyo3(signature = (values=None))]
            fn __new__(py: Python<'_>, values: Option<&Bound<'_, PyAny>>) -> CardPyResult<Self> {
                Ok(Self {
                    values: option_values(py, values, None)?,
                })
            }

            /// Return the options as a Python dictionary for interface calls.
            fn to_dict(&self, py: Python<'_>) -> Py<PyDict> {
                self.values.clone_ref(py)
            }
        }
    };
}

option_methods!(PyModelSaveArgs);
option_methods!(PyDataLoadArgs);
option_methods!(PyModelLoadArgs);

#[pymethods]
impl PyDataSaveArgs {
    /// Create data-interface save options.
    ///
    /// `copy_bytes` is copied into the options dictionary when provided.
    ///
    /// # Errors
    ///
    /// Returns a stable SDK error when `values` cannot be converted by Python
    /// `dict()` or copied into the options dictionary.
    #[new]
    #[pyo3(signature = (values=None, copy_bytes=None))]
    fn __new__(
        py: Python<'_>,
        values: Option<&Bound<'_, PyAny>>,
        copy_bytes: Option<bool>,
    ) -> CardPyResult<Self> {
        Ok(Self {
            values: option_values(py, values, copy_bytes.map(|value| ("copy_bytes", value)))?,
        })
    }

    /// Return the options as a Python dictionary for the data interface.
    fn to_dict(&self, py: Python<'_>) -> Py<PyDict> {
        self.values.clone_ref(py)
    }
}

/// A metadata-only Card list item.
#[pyclass(module = "wyrd.cards", name = "CardSummary")]
pub struct PyCardSummary {
    /// Registry summary projected read-only through the Python getters.
    inner: CardSummary,
}

#[pymethods]
impl PyCardSummary {
    /// Card UID.
    #[getter]
    fn uid(&self) -> String {
        self.inner.card_uid.to_string()
    }

    /// Card kind.
    #[getter]
    fn kind(&self) -> Kind {
        Kind::from_card_kind(&self.inner.kind)
    }

    /// Card name.
    #[getter]
    fn name(&self) -> String {
        self.inner.name.to_string()
    }

    /// Exact resolved version.
    #[getter]
    fn version(&self) -> String {
        self.inner.version.to_string()
    }

    /// BLAKE3 specification hash.
    #[getter]
    fn spec_hash(&self) -> &str {
        &self.inner.spec_hash
    }

    /// Optional BLAKE3 artifact manifest hash.
    #[getter]
    fn artifact_hash(&self) -> Option<&str> {
        self.inner.artifact_hash.as_deref()
    }

    /// A Service Card's description; `None` for other kinds.
    #[getter]
    fn description(&self) -> Option<&str> {
        self.inner.description.as_deref()
    }

    /// Server lifecycle status.
    #[getter]
    fn status(&self) -> &'static str {
        lifecycle_status_name(self.inner.status)
    }

    /// Creation timestamp in RFC 3339 form.
    #[getter]
    fn created_at(&self) -> String {
        self.inner.created_at.to_rfc3339()
    }

    /// Last update timestamp in RFC 3339 form.
    #[getter]
    fn updated_at(&self) -> String {
        self.inner.updated_at.to_rfc3339()
    }

    /// Exact Card reference represented by this summary.
    #[getter]
    fn card_ref(&self) -> CardRefPy {
        CardRefPy(card_ref_from_summary(&self.inner))
    }
}

/// Cursor-paginated metadata-only Card list.
#[pyclass(module = "wyrd.cards", name = "CardList")]
pub struct PyCardList {
    /// Summaries in server order for this page.
    items: Vec<PyCardSummary>,
    /// Exact references derived once from `items`, in the same order.
    refs: Vec<CardRefPy>,
    /// Opaque server cursor for the next page, absent on the last page.
    next_cursor: Option<String>,
}

#[pymethods]
impl PyCardList {
    /// Metadata-only Card summaries in this page.
    #[getter]
    fn items(&self) -> Vec<PyCardSummary> {
        self.items
            .iter()
            .map(|item| PyCardSummary {
                inner: item.inner.clone(),
            })
            .collect()
    }

    /// Exact references in this page.
    #[getter]
    fn refs(&self) -> Vec<CardRefPy> {
        self.refs.clone()
    }

    /// Opaque cursor for the next page.
    #[getter]
    fn next_cursor(&self) -> Option<String> {
        self.next_cursor.clone()
    }
}

/// The caller's readable Card inventory: per-kind counts in the server's
/// display order and the newest registrations, newest first.
#[pyclass(module = "wyrd.cards", name = "CardInventory", frozen)]
pub struct PyCardInventory {
    /// The server response, projected read-only through the getters.
    inner: CardInventoryResponse,
}

#[pymethods]
impl PyCardInventory {
    /// `(kind, count)` for each kind holding a readable version, in the
    /// server's display order.
    #[getter]
    fn counts(&self) -> Vec<(Kind, i64)> {
        self.inner
            .counts
            .iter()
            .map(|count| (Kind::from_card_kind(&count.kind), count.count))
            .collect()
    }

    /// The newest readable registrations, newest first.
    #[getter]
    fn recent(&self) -> Vec<PyCardSummary> {
        self.inner
            .recent
            .iter()
            .map(|inner| PyCardSummary {
                inner: inner.clone(),
            })
            .collect()
    }
}

/// One Card a lookup matched: its summary, and its stored spec and inbound
/// referrers when requested.
#[pyclass(module = "wyrd.cards", name = "CardLookupItem", frozen, get_all)]
pub struct PyCardLookupItem {
    /// The Card's metadata summary.
    card: Py<PyCardSummary>,
    /// The stored spec, when `include_spec` was requested.
    spec: Option<Py<PyAny>>,
    /// Exact refs of the first 50 live, readable Cards referencing this
    /// one, when `include_inbound` was requested.
    inbound_refs: Option<Vec<CardRefPy>>,
    /// Whether more readable Cards reference this one than `inbound_refs`
    /// holds.
    more_inbound: bool,
}

impl PyCardLookupItem {
    /// Project one wire item.
    ///
    /// # Errors
    /// Returns an error when the summary or spec cannot become Python values.
    fn new(py: Python<'_>, item: CardLookupItem) -> CardPyResult<Self> {
        Ok(Self {
            card: Py::new(py, PyCardSummary { inner: item.card })?,
            spec: item
                .spec
                .as_ref()
                .map(|spec| json_to_py(py, spec))
                .transpose()?,
            inbound_refs: item
                .inbound_refs
                .map(|refs| refs.into_iter().map(CardRefPy).collect()),
            more_inbound: item.more_inbound,
        })
    }
}

/// One page of related Cards.
#[pyclass(module = "wyrd.cards", name = "RelatedCards", frozen, get_all)]
pub struct PyRelatedCards {
    /// Related Cards by kind, name, version and UID.
    items: Vec<Py<PyCardLookupItem>>,
    /// Opaque cursor for the next page, absent on the last page.
    next_cursor: Option<String>,
}

/// One Repository listing row: a declared family, or an undeclared
/// repository the GitHub connection reaches.
#[pyclass(module = "wyrd.cards", name = "RepositoryEntry", frozen, get_all)]
pub struct PyRepositoryEntry {
    /// The Repository family name; absent for an undeclared repository.
    name: Option<String>,
    /// The provider repository id.
    repository_id: Option<String>,
    /// The GitHub `owner/name` the connection reaches, if any.
    full_name: Option<String>,
    /// Live versions in the family.
    versions: i64,
    /// The selected version, if any.
    selected_version: Option<String>,
    /// The version the family opens on: selected, else newest.
    opens: Option<String>,
    /// Verifier bindings the selected version declares.
    bindings: i64,
    /// `ready`, `inactive`, `none`, `unselected` or `undeclared`.
    readiness: String,
}

impl From<RepositoryEntry> for PyRepositoryEntry {
    fn from(entry: RepositoryEntry) -> Self {
        Self {
            name: entry.name.map(|name| name.to_string()),
            repository_id: entry.repository_id,
            full_name: entry.full_name,
            versions: entry.versions,
            selected_version: entry.selected_version.map(|version| version.to_string()),
            opens: entry.opens.map(|version| version.to_string()),
            bindings: entry.bindings,
            readiness: serde_json::to_value(entry.readiness)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default(),
        }
    }
}

/// One Repository listing page.
#[pyclass(module = "wyrd.cards", name = "RepositoryList", frozen, get_all)]
pub struct PyRepositoryList {
    /// Rows in server order: declared families by name, then undeclared
    /// repositories by `owner/name`.
    items: Vec<Py<PyRepositoryEntry>>,
    /// Opaque cursor for the next page, absent on the last page.
    next_cursor: Option<String>,
    /// Rows matching the filters across every page.
    total: i64,
    /// Whether undeclared repositories were listed.
    undeclared_included: bool,
}

/// One dependency-first declaration outcome.
#[pyclass(module = "wyrd.cards", name = "DeclarationOutcome")]
pub struct PyDeclarationOutcome {
    /// Native per-Card outcome projected read-only through the Python getters.
    inner: CardDeclarationOutcome,
}

#[pymethods]
impl PyDeclarationOutcome {
    /// Server-resolved identity.
    #[getter]
    fn card_ref(&self) -> CardRefPy {
        CardRefPy(self.inner.card_ref.clone())
    }

    /// Resolved specification hash.
    #[getter]
    fn spec_hash(&self) -> &str {
        &self.inner.spec_hash
    }

    /// Resolved artifact manifest hash.
    #[getter]
    fn artifact_hash(&self) -> Option<&str> {
        self.inner.artifact_hash.as_deref()
    }

    /// Final lifecycle status.
    #[getter]
    fn status(&self) -> &'static str {
        lifecycle_status_name(self.inner.status)
    }

    /// Declaration result.
    #[getter]
    fn outcome(&self) -> &'static str {
        declaration_outcome_name(self.inner.outcome)
    }

    /// Durable Card blob URI when one was written.
    #[getter]
    fn card_blob_uri(&self) -> Option<String> {
        self.inner.card_blob_uri.as_ref().map(ToString::to_string)
    }
}

/// Public declaration result returned after upload and completion succeed.
#[pyclass(module = "wyrd.cards", name = "DeclarationReceipt")]
pub struct PyDeclarationReceipt {
    /// Completed native receipt; its root and outcomes are projected on access.
    inner: DeclarationReceipt,
}

/// Wrap the native receipt; fields are projected lazily by the Python getters.
impl From<DeclarationReceipt> for PyDeclarationReceipt {
    /// Take ownership of the completed native receipt.
    fn from(inner: DeclarationReceipt) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyDeclarationReceipt {
    /// Server-resolved graph root.
    #[getter]
    fn root(&self) -> CardRefPy {
        CardRefPy(self.inner.root.clone())
    }

    /// Dependency-first declaration outcomes.
    #[getter]
    fn outcomes(&self) -> Vec<PyDeclarationOutcome> {
        self.inner
            .outcomes
            .iter()
            .cloned()
            .map(|inner| PyDeclarationOutcome { inner })
            .collect()
    }
}

/// Tenant-scoped client for declared Wyrd Cards.
///
/// `Cards` owns the connection and authentication context used by registry
/// operations. Use the kind-specific properties for normal Python calls:
///
/// ```python
/// cards = Cards()
/// reference = cards.model.resolve_latest(name="fraud-model")
/// model = cards.model.get(uid=reference.uid)
/// ```
///
/// `get` retrieves and validates the serialized Card envelope without
/// downloading artifacts. `pull` publishes a Service graph bundle that
/// `WyrdState.from_path` loads into runtime objects.
#[pyclass(module = "wyrd.cards", name = "Cards")]
pub struct PyCards {
    /// The registry connection, connected on the first registry operation;
    /// typed views share it, so they reuse the same transport and tenant
    /// context.
    inner: SharedCards,
}

/// One `Cards` handle's deferred connection, shared by the parent and every
/// typed view selected from it.
///
/// Selecting a view clones only this pointer, so it performs no IO; the
/// first registry operation on the parent or any view connects once, and all
/// of them reuse that connection.
#[derive(Clone)]
struct SharedCards(Arc<crate::client::LazyConnection<Cards>>);

impl SharedCards {
    /// Return the connected registry handle, connecting it on first use.
    ///
    /// # Errors
    /// Returns the stable configuration, credential, or refused-exchange
    /// error of the shared Rust `Cards::connect`.
    fn get(&self, py: Python<'_>) -> CardPyResult<&Cards> {
        self.0
            .get(py, |client| async move {
                match client {
                    Some(client) => Cards::connect_with(&client).await,
                    None => Cards::connect().await,
                }
            })
            .map_err(WyrdPyError::from)
    }
}

impl PyCards {
    /// Return the connected registry handle, connecting it on first use.
    ///
    /// # Errors
    /// As [`SharedCards::get`].
    fn cards(&self, py: Python<'_>) -> CardPyResult<&Cards> {
        self.inner.get(py)
    }
}

#[pymethods]
impl PyCards {
    /// Build a tenant-scoped Card client acting as `client`, performing no IO.
    ///
    /// The client, or the ambient chain when `client` is omitted, resolves
    /// and connects once on the first server operation, exactly as `connect`
    /// does. The kind-specific properties share that one connection.
    ///
    /// # Arguments
    /// * `client` - The `WyrdClient` every registry call is sent as, or `None`
    ///   for the ambient chain.
    #[new]
    #[pyo3(signature = (client=None))]
    fn __new__(client: Option<PyRef<'_, PyWyrdClient>>) -> Self {
        Self {
            inner: SharedCards(Arc::new(crate::client::LazyConnection::new(
                client.as_deref(),
            ))),
        }
    }

    /// Connect a tenant-scoped Card client acting as `client` now.
    ///
    /// Resolves the client (the ambient chain when omitted) and completes any
    /// credential exchange it requires before returning; a supplied bearer
    /// or fresh cached token is reused without a request.
    ///
    /// # Arguments
    /// * `client` - The `WyrdClient` every registry call is sent as, or `None`
    ///   for the ambient chain.
    ///
    /// # Errors
    /// Returns the stable configuration, credential, or refused-exchange
    /// error.
    #[staticmethod]
    #[pyo3(signature = (client=None))]
    fn connect(py: Python<'_>, client: Option<PyRef<'_, PyWyrdClient>>) -> CardPyResult<Self> {
        let handle = Self::__new__(client);
        handle.cards(py)?;
        Ok(handle)
    }

    /// Return the typed view for `DataCard` operations.
    ///
    /// Use `cards.data.get`, `cards.data.declare`, `cards.data.list`,
    /// `cards.data.resolve_latest`, and `cards.data.delete`. Selecting the view
    /// performs no IO; it shares the parent's connection and tenant context,
    /// made on the first registry operation.
    ///
    #[getter]
    fn data(&self) -> PyDataCardRegistry {
        PyDataCardRegistry {
            inner: self.inner.clone(),
        }
    }

    /// Return the typed view for `ModelCard` operations.
    ///
    /// Use `cards.model.get`, `cards.model.declare`, `cards.model.list`,
    /// `cards.model.resolve_latest`, and `cards.model.delete`. Selecting the
    /// view performs no IO; it shares the parent's connection and tenant
    /// context, made on the first registry operation.
    ///
    #[getter]
    fn model(&self) -> PyModelCardRegistry {
        PyModelCardRegistry {
            inner: self.inner.clone(),
        }
    }

    /// Return the typed view for `PromptCard` operations.
    ///
    /// Use `cards.prompt.get`, `cards.prompt.declare`, `cards.prompt.list`,
    /// `cards.prompt.resolve_latest`, and `cards.prompt.delete`. Prompt cards
    /// have no separate artifact hydration step. Selecting the view performs
    /// no IO; it shares the parent's connection and tenant context, made on
    /// the first registry operation.
    ///
    #[getter]
    fn prompt(&self) -> PyPromptCardRegistry {
        PyPromptCardRegistry {
            inner: self.inner.clone(),
        }
    }

    /// Declare an authored Card graph, a Card file or bundle directory, or a
    /// caller-owned `DataCard`, `ModelCard`, or `PromptCard`.
    ///
    /// An authored Card from `wyrd.verify` is copied as it is now,
    /// validated, and declared through the shared Rust declaration: each
    /// local Artifact it references is published first as its own
    /// submission, then the graph; a later graph failure leaves those
    /// Artifacts registered. A path declares through the shared file loader.
    /// Neither takes `version_bump` or `save_args`.
    ///
    /// For a holder, declaration serializes the complete Card envelope, saves `DataCard` or
    /// `ModelCard` artifacts through the attached interface, uploads the
    /// resulting manifest, and waits for server completion. On success, the
    /// same caller-owned card is updated with the server-assigned UID,
    /// resolved version, and normalized identity fields.
    ///
    /// # Arguments
    /// * `card` - An authored Card, a Card file or bundle path, or a native
    ///   Wyrd card holder to declare.
    /// * `version_bump` - Version intent. Defaults to server-compatible `VersionBump.Patch`.
    ///   Use `VersionBump.pre`, `build`, or `pre_build` for version metadata.
    /// * `save_args` - `DataSaveArgs` or `ModelSaveArgs` forwarded to the
    ///   corresponding artifact interface. Prompt cards do not accept it.
    ///
    /// # Returns
    /// A receipt containing the resolved root reference and declaration
    /// outcomes.
    ///
    /// # Errors
    /// Returns a Wyrd error when the holder is unsupported, required interface
    /// data is missing, serialization or artifact saving fails, the server
    /// rejects the declaration, or completion fails.
    #[pyo3(signature = (card, version_bump=None, save_args=None))]
    fn declare(
        &self,
        py: Python<'_>,
        card: &Bound<'_, PyAny>,
        version_bump: Option<&Bound<'_, PyAny>>,
        save_args: Option<&Bound<'_, PyAny>>,
    ) -> CardPyResult<PyDeclarationReceipt> {
        let Some(input) = crate::verify::definitions::declarable(card) else {
            return PythonCardRegistry::new(self.cards(py)?).declare(
                py,
                card,
                version_bump,
                save_args,
            );
        };
        if version_bump.is_some() || save_args.is_some() {
            return Err(invalid_argument(
                "card",
                "an authored Card or path declares without version_bump or save_args",
            )
            .into());
        }
        crate::trace::block_on(py, self.cards(py)?.declare(input))
            .map(PyDeclarationReceipt::from)
            .map_err(WyrdPyError::from)
    }

    /// Declare a Card from a local Card file or bundle directory.
    ///
    /// Use `declare` for Python-authored `DataCard`, `ModelCard`, and
    /// `PromptCard` objects. This method is for file-based Cards that the
    /// shared loader can validate and materialize.
    ///
    /// # Arguments
    /// * `path` - A Card file or a bundle directory, as `str` or `PathLike`.
    ///
    /// # Returns
    /// A receipt for the completed declaration.
    ///
    /// # Errors
    /// Returns a Wyrd error when the bundle is invalid, its artifacts cannot
    /// be read, or declaration does not complete.
    #[pyo3(signature = (path))]
    fn declare_from_path(
        &self,
        py: Python<'_>,
        path: PathBuf,
    ) -> CardPyResult<PyDeclarationReceipt> {
        crate::trace::block_on(py, self.cards(py)?.declare_from_path(&path))
            .map(PyDeclarationReceipt::from)
            .map_err(WyrdPyError::from)
    }

    /// Publish one file or directory as an Artifact Card.
    ///
    /// Thin projection of the shared Rust `Cards::upload_artifact`, run with
    /// the GIL released: a file keeps its basename, a directory keeps every
    /// regular file at its relative path, byte for byte. Every argument is
    /// validated before any request is sent.
    ///
    /// # Arguments
    /// * `source` - The regular file or directory to publish.
    /// * `metadata` - The Card `Metadata` mapping: `name`, an optional exact
    ///   `version` or version scope, and any `labels` or `annotations`.
    /// * `version_bump` - A `VersionBump` the server applies, or `None`; the
    ///   bump is never read from `metadata`.
    /// * `spec` - The `ArtifactSpec` mapping; defaults to
    ///   `{"artifact_kind": "file"}`.
    ///
    /// # Returns
    /// The exact Active `CardRef`, UID included.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` naming the field for an invalid
    /// metadata, name, bump, or spec, and a Wyrd error for an invalid
    /// source or a failed declaration.
    #[pyo3(signature = (source, metadata, *, version_bump=None, spec=None))]
    fn upload_artifact(
        slf: &Bound<'_, Self>,
        source: PathBuf,
        metadata: &Bound<'_, PyAny>,
        version_bump: Option<&Bound<'_, PyAny>>,
        spec: Option<&Bound<'_, PyAny>>,
    ) -> CardPyResult<CardRefPy> {
        let py = slf.py();
        let authored = json_value(py, "metadata", metadata)?;
        if authored.get("bump").is_some() {
            return Err(invalid_argument("metadata.bump", "pass version_bump instead").into());
        }
        let name = authored
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        CardName::new(name).map_err(|error| invalid_argument("metadata.name", error))?;
        let mut metadata: Metadata = serde_json::from_value(authored)
            .map_err(|error| invalid_argument("metadata", error))?;
        metadata.bump = version_bump.map(parse_version_bump).transpose()?;
        let spec = match spec {
            Some(value) => serde_json::from_value(json_value(py, "spec", value)?)
                .map_err(|error| invalid_argument("spec", error))?,
            None => wyrd_spec::card::artifact::ArtifactSpec {
                artifact_kind: "file".to_owned(),
                ..wyrd_spec::card::artifact::ArtifactSpec::default()
            },
        };
        let this = slf.borrow();
        let cards = this.cards(py)?;
        crate::trace::block_on(py, cards.upload_artifact(&source, metadata, spec))
            .map(CardRefPy)
            .map_err(WyrdPyError::from)
    }

    /// List the files one declared Card holds, from the server inventory.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef` carrying its kind, name, and version.
    ///
    /// # Returns
    /// One dict per file with `relative_path`, `size_bytes`, base64
    /// `sha256`, and `content_type`, in path order.
    ///
    /// # Errors
    /// Returns a Wyrd error when the Card is absent or unauthorized or the
    /// server request fails.
    #[pyo3(signature = (card_ref))]
    fn list_artifacts(
        &self,
        py: Python<'_>,
        card_ref: PyRef<'_, CardRefPy>,
    ) -> CardPyResult<Py<PyAny>> {
        let selector = CardSelector::exact(card_ref.0.clone());
        let inventory = crate::trace::block_on(py, self.cards(py)?.list_artifacts(selector))
            .map_err(WyrdPyError::from)?;
        json_to_py(py, &serde_json::to_value(inventory.artifacts)?)
    }

    /// Fetch one declared Card by exact reference as its complete envelope.
    ///
    /// The shared Rust `Cards::get` reads the envelope while the GIL is
    /// released and rejects a response whose identity differs from the
    /// requested reference. The native `Card` is then retained by a
    /// `CardEnvelope` whose `card_ref` is the requested identity pinned to the
    /// server's UID. Registry reads pull no graph, so the envelope carries
    /// no aliases, and no artifact bytes are downloaded.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef` carrying its kind, name, and version.
    ///
    /// # Errors
    /// Returns a Wyrd error when the Card is absent, the server request fails, or the response identity differs
    /// from the request.
    #[pyo3(signature = (card_ref))]
    fn get(&self, py: Python<'_>, card_ref: PyRef<'_, CardRefPy>) -> CardPyResult<PyCardEnvelope> {
        let requested = card_ref.0.clone();
        let selector = CardSelector::exact(requested.clone());
        let card =
            crate::trace::block_on(py, self.cards(py)?.get(selector)).map_err(WyrdPyError::from)?;
        let card_ref = CardRef {
            uid: card.metadata.uid.clone().or(requested.uid),
            ..requested
        };
        Ok(PyCardEnvelope {
            card: Arc::new(card),
            card_ref,
            aliases: Vec::new(),
        })
    }

    /// List metadata-only summaries of declared Cards of any kind.
    ///
    /// # Arguments
    /// * `kind` - Only Cards of this kind, as a `CardKind` or its wire name,
    ///   or `None` for every kind.
    /// * `kwargs` - The typed views' `list` filters: `name`,
    ///   `version_range`, `status`, `filter`, `include_prerelease`, `limit`,
    ///   and `cursor`.
    ///
    /// # Errors
    /// Returns a Wyrd error for an unknown kind, an invalid filter, or a
    /// failed server request.
    #[pyo3(signature = (*, kind=None, **kwargs))]
    fn list(
        &self,
        py: Python<'_>,
        kind: Option<&Bound<'_, PyAny>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<PyCardList> {
        let kind = kind.map(parse_kind).transpose()?;
        Ok(list_registry(
            py,
            self.cards(py)?,
            kind,
            RegistryListQuery::from_kwargs(kwargs)?,
        )?)
    }

    /// Count the caller's readable Card versions per kind and return the
    /// newest registrations.
    ///
    /// The registry call runs detached from the GIL on the shared runtime.
    ///
    /// # Errors
    /// Returns `WYRD_PERMISSION_403_DENIED_RBAC` when the caller holds no Card
    /// read grant, and a Wyrd error when the server request fails.
    fn inventory(&self, py: Python<'_>) -> CardPyResult<PyCardInventory> {
        crate::trace::block_on(py, self.cards(py)?.inventory())
            .map(|inner| PyCardInventory { inner })
            .map_err(WyrdPyError::from)
    }

    /// Read many Cards by exact ref or UID in one request.
    ///
    /// Every live Card named that the caller may read is returned once, in
    /// kind, name and version order; absent, deleted and hidden Cards are
    /// omitted. The registry call runs detached from the GIL.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` for an invalid UID,
    /// `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE` above 1000 refs and UIDs,
    /// `WYRD_PERMISSION_403_DENIED_RBAC` without Card read, and a Wyrd error
    /// when the server request fails.
    #[pyo3(signature = (refs=Vec::new(), uids=Vec::new(), *, include_spec=false, include_inbound=false))]
    fn lookup(
        &self,
        py: Python<'_>,
        refs: Vec<PyRef<'_, CardRefPy>>,
        uids: Vec<String>,
        include_spec: bool,
        include_inbound: bool,
    ) -> CardPyResult<Vec<PyCardLookupItem>> {
        let request = CardLookupRequest {
            refs: refs.iter().map(|card_ref| card_ref.0.clone()).collect(),
            uids: uids
                .into_iter()
                .map(CardUid::new)
                .collect::<Result<_, _>>()
                .map_err(|error| invalid_argument("uids", error))?,
            include_spec,
            include_inbound,
        };
        let response = crate::trace::block_on(py, self.cards(py)?.lookup(&request))
            .map_err(WyrdPyError::from)?;
        response
            .items
            .into_iter()
            .map(|item| PyCardLookupItem::new(py, item))
            .collect()
    }

    /// Resolve an ordered selection of exact sets and rules on the server.
    ///
    /// # Errors
    /// Returns the server's refusal if any dependency is unavailable.
    #[pyo3(signature = (*, requirement_sets=Vec::new(), requirements=Vec::new()))]
    fn resolve_requirements(
        &self,
        py: Python<'_>,
        requirement_sets: Vec<PyRef<'_, CardRefPy>>,
        requirements: Vec<PyRef<'_, CardRefPy>>,
    ) -> CardPyResult<Py<PyAny>> {
        let selection = RequirementSelection {
            requirement_sets: requirement_sets
                .iter()
                .map(|reference| reference.0.clone())
                .collect(),
            requirements: requirements
                .iter()
                .map(|reference| reference.0.clone())
                .collect(),
        };
        let manifest = crate::trace::block_on(py, self.cards(py)?.resolve_requirements(&selection))
            .map_err(WyrdPyError::from)?;
        json_to_py(py, &serde_json::to_value(manifest)?)
    }

    /// Read a page of actual invocations of an exact rule.
    #[pyo3(signature = (rule, *, subject=None, limit=None, after=None))]
    fn requirement_history(
        &self,
        py: Python<'_>,
        rule: PyRef<'_, CardRefPy>,
        subject: Option<PyRef<'_, CardRefPy>>,
        limit: Option<u32>,
        after: Option<&Bound<'_, PyAny>>,
    ) -> CardPyResult<Py<PyAny>> {
        let after = after
            .map(|value| {
                json_value(py, "after", value).and_then(|value| {
                    serde_json::from_value::<RequirementHistoryPosition>(value)
                        .map_err(|error| invalid_argument("after", error))
                })
            })
            .transpose()?;
        let request = RequirementHistoryRequest {
            rule: rule.0.clone(),
            subject: subject.map(|s| s.0.clone()),
            limit,
            after,
        };
        let page = crate::trace::block_on(py, self.cards(py)?.requirement_history(&request))
            .map_err(WyrdPyError::from)?;
        json_to_py(py, &serde_json::to_value(page)?)
    }

    /// Publish an operator configured protected Verifier.
    fn publish_protected(
        &self,
        py: Python<'_>,
        verifier: PyRef<'_, CardRefPy>,
    ) -> CardPyResult<()> {
        crate::trace::block_on(py, self.cards(py)?.publish_protected(&verifier.0))
            .map_err(WyrdPyError::from)
    }

    /// Revoke a protected Verifier publication.
    fn revoke_protected(&self, py: Python<'_>, verifier: PyRef<'_, CardRefPy>) -> CardPyResult<()> {
        crate::trace::block_on(py, self.cards(py)?.revoke_protected(&verifier.0))
            .map_err(WyrdPyError::from)
    }

    /// Inspect a private root under the caller's explicit inspection grant.
    fn inspect_protected(
        &self,
        py: Python<'_>,
        verifier: PyRef<'_, CardRefPy>,
    ) -> CardPyResult<Py<PyAny>> {
        let card = crate::trace::block_on(py, self.cards(py)?.inspect_protected(&verifier.0))
            .map_err(WyrdPyError::from)?;
        json_to_py(py, &serde_json::to_value(card)?)
    }

    /// Execute a protected Verifier with inline JSON evidence.
    fn execute_protected(
        &self,
        py: Python<'_>,
        request: &Bound<'_, PyAny>,
    ) -> CardPyResult<Py<PyAny>> {
        let request: ProtectedExecutionRequest =
            serde_json::from_value(json_value(py, "request", request)?)
                .map_err(|error| invalid_argument("request", error))?;
        let receipt = crate::trace::block_on(py, self.cards(py)?.execute_protected(&request))
            .map_err(WyrdPyError::from)?;
        json_to_py(py, &serde_json::to_value(receipt)?)
    }

    /// Read an approved protected execution projection.
    fn protected_result(&self, py: Python<'_>, execution_id: &str) -> CardPyResult<Py<PyAny>> {
        let id = execution_id
            .parse::<ExecutionId>()
            .map_err(|error| invalid_argument("execution_id", error))?;
        let result = crate::trace::block_on(py, self.cards(py)?.protected_result(id))
            .map_err(WyrdPyError::from)?;
        json_to_py(py, &serde_json::to_value(result)?)
    }

    /// Read one page of the live, readable Cards related to one exact Card.
    ///
    /// `direction` is `inbound` (Cards referencing `card_ref`) or `outbound`
    /// (Cards it references). The registry call runs detached from the GIL.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` for an unknown direction or kind,
    /// `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for a foreign cursor,
    /// `WYRD_PERMISSION_403_DENIED_RBAC` without Card read, and a Wyrd error
    /// when the server request fails.
    #[pyo3(signature = (card_ref, direction, *, kinds=Vec::new(), include_spec=false, include_inbound=false, cursor=None))]
    fn related(
        slf: PyRef<'_, Self>,
        card_ref: PyRef<'_, CardRefPy>,
        direction: String,
        kinds: Vec<Bound<'_, PyAny>>,
        include_spec: bool,
        include_inbound: bool,
        cursor: Option<String>,
    ) -> CardPyResult<PyRelatedCards> {
        let py = slf.py();
        let request = RelatedCardsRequest {
            card_ref: card_ref.0.clone(),
            direction: serde_json::from_value::<RelatedDirection>(Value::String(direction))
                .map_err(|error| invalid_argument("direction", error))?,
            kinds: kinds.iter().map(parse_kind).collect::<Result<_, _>>()?,
            include_spec,
            include_inbound,
            cursor,
        };
        let page = crate::trace::block_on(py, slf.cards(py)?.related(&request))
            .map_err(WyrdPyError::from)?;
        Ok(PyRelatedCards {
            items: page
                .items
                .into_iter()
                .map(|item| Ok(Py::new(py, PyCardLookupItem::new(py, item)?)?))
                .collect::<CardPyResult<_>>()?,
            next_cursor: page.next_cursor,
        })
    }

    /// List one page of Repository families with their selected version,
    /// `owner/name`, binding count and readiness.
    ///
    /// Undeclared repositories the GitHub connection reaches follow the
    /// families when the caller may read the connection. The registry call
    /// runs detached from the GIL.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` for an unknown `show`,
    /// `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE` outside a page of 1 to
    /// 200, `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for a foreign cursor,
    /// `WYRD_PERMISSION_403_DENIED_RBAC` without Card read, and a Wyrd error
    /// when the server request fails.
    #[pyo3(signature = (*, query=None, show=None, repository_id=None, reachable=false, limit=None, cursor=None))]
    fn repositories(
        slf: PyRef<'_, Self>,
        query: Option<String>,
        show: Option<String>,
        repository_id: Option<String>,
        reachable: bool,
        limit: Option<i32>,
        cursor: Option<String>,
    ) -> CardPyResult<PyRepositoryList> {
        let py = slf.py();
        let show = show
            .map(|show| serde_json::from_value::<RepositoryShow>(Value::String(show)))
            .transpose()
            .map_err(|error| invalid_argument("show", error))?;
        let request = ListRepositoriesRequest {
            query,
            show,
            repository_id,
            reachable,
            limit,
            cursor,
        };
        let page = crate::trace::block_on(py, slf.cards(py)?.repositories(&request))
            .map_err(WyrdPyError::from)?;
        Ok(PyRepositoryList {
            items: page
                .items
                .into_iter()
                .map(|entry| Py::new(py, PyRepositoryEntry::from(entry)))
                .collect::<PyResult<_>>()?,
            next_cursor: page.next_cursor,
            total: page.total,
            undeclared_included: page.undeclared_included,
        })
    }

    /// Resolve the latest Active version of one named Card to an exact reference.
    ///
    /// # Arguments
    /// * `kind` - The Card kind, as a `CardKind` or its wire name.
    /// * `name` - The Card name.
    ///
    /// # Errors
    /// Returns a Wyrd error for an invalid kind or name, or when no Active
    /// Card matches.
    #[pyo3(signature = (kind, name))]
    fn resolve_latest(
        &self,
        py: Python<'_>,
        kind: &Bound<'_, PyAny>,
        name: &str,
    ) -> CardPyResult<CardRefPy> {
        resolve_latest_registry(py, self.cards(py)?, parse_kind(kind)?, name)
    }

    /// Delete one declared Card, of any kind, by exact reference.
    ///
    /// The Card is marked deleted and its stored artifacts are removed.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef` carrying its kind, name, and version.
    ///
    /// # Errors
    /// Returns a Wyrd error when the Card is absent, still referenced, or the
    /// deletion is refused.
    #[pyo3(signature = (card_ref))]
    fn delete(&self, py: Python<'_>, card_ref: PyRef<'_, CardRefPy>) -> CardPyResult<()> {
        let selector = CardSelector::exact(card_ref.0.clone());
        crate::trace::block_on(py, self.cards(py)?.delete(selector)).map_err(WyrdPyError::from)
    }

    /// Pull a declared Card's reachable graph into a local bundle.
    ///
    /// Thin projection of the shared Rust `Cards::pull`, run with the GIL
    /// released. The bundle is published atomically under `destination`,
    /// ready for `WyrdState.from_path`.
    ///
    /// # Arguments
    /// * `card_ref` - The root Card's exact reference.
    /// * `destination` - The bundle directory to publish.
    /// * `metadata_only` - `True` writes Card metadata only; `False` also
    ///   downloads and verifies every artifact.
    ///
    /// # Errors
    /// Returns a Wyrd error when the graph cannot be resolved, the destination
    /// is invalid, an artifact cannot be downloaded or verified, or the bundle
    /// cannot be published.
    #[pyo3(signature = (card_ref, destination, metadata_only=false))]
    fn pull(
        &self,
        py: Python<'_>,
        card_ref: PyRef<'_, CardRefPy>,
        destination: PathBuf,
        metadata_only: bool,
    ) -> CardPyResult<PyPullSummary> {
        let selector = CardSelector::exact(card_ref.0.clone());
        let mode = if metadata_only {
            BundleMode::MetadataOnly
        } else {
            BundleMode::Complete
        };
        crate::trace::block_on(py, self.cards(py)?.pull(selector, &destination, mode))
            .map(PyPullSummary::from)
            .map_err(WyrdPyError::from)
    }
}

/// Result of one published pull: `Cards.pull` and the test CLI `pull`.
#[pyclass(module = "wyrd.cards", name = "PullSummary", frozen)]
pub struct PyPullSummary {
    /// The shared Rust summary every getter reads.
    inner: PullSummary,
}

/// Wraps a shared Rust summary for Python.
impl From<PullSummary> for PyPullSummary {
    /// Takes ownership of `inner`; no field is copied.
    fn from(inner: PullSummary) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyPullSummary {
    /// The exact resolved root reference.
    #[getter]
    fn root(&self) -> CardRefPy {
        CardRefPy(self.inner.root.clone())
    }

    /// The published bundle directory.
    #[getter]
    fn destination(&self) -> PathBuf {
        self.inner.destination.clone()
    }

    /// `"complete"` or `"metadata"`.
    #[getter]
    fn mode(&self) -> String {
        self.inner.mode.to_string()
    }

    /// Number of unique Cards in the bundle.
    #[getter]
    fn card_count(&self) -> usize {
        self.inner.card_count
    }

    /// Number of server-owned artifact inventory entries.
    #[getter]
    fn artifact_count(&self) -> usize {
        self.inner.artifact_count
    }

    /// Number of artifact payloads downloaded and verified.
    #[getter]
    fn downloaded_artifact_count(&self) -> usize {
        self.inner.downloaded_artifact_count
    }
}

/// Typed operations for declared `DataCard` objects.
///
/// Obtain this view from `Cards.data`. It uses the connection and tenant
/// context from the parent `Cards` object. Callers normally do not construct
/// this type directly.
#[pyclass(module = "wyrd.cards", name = "DataCardRegistry")]
pub struct PyDataCardRegistry {
    /// The parent `Cards` handle's shared connection and tenant context,
    /// connected on the first registry operation.
    inner: SharedCards,
}

/// Typed operations for declared `ModelCard` objects.
///
/// Obtain this view from `Cards.model`. It uses the connection and tenant
/// context from the parent `Cards` object. Callers normally do not construct
/// this type directly.
#[pyclass(module = "wyrd.cards", name = "ModelCardRegistry")]
pub struct PyModelCardRegistry {
    /// The parent `Cards` handle's shared connection and tenant context,
    /// connected on the first registry operation.
    inner: SharedCards,
}

/// Typed operations for declared `PromptCard` objects.
///
/// Obtain this view from `Cards.prompt`. Prompt cards have no artifact save or
/// load options. Callers normally do not construct this type directly.
#[pyclass(module = "wyrd.cards", name = "PromptCardRegistry")]
pub struct PyPromptCardRegistry {
    /// The parent `Cards` handle's shared connection and tenant context,
    /// connected on the first registry operation.
    inner: SharedCards,
}

/// Owned typed arguments shared by Data, Model, and Prompt registry lists.
///
/// `PyO3` collects keyword-only list arguments into one dictionary. This
/// value validates the accepted keyword set and releases every dictionary
/// borrow before registry IO begins.
struct RegistryListQuery {
    /// Optional Card name filter.
    name: Option<String>,
    /// Optional semantic-version range filter.
    version_range: Option<String>,
    /// Optional Card lifecycle status filter.
    status: Option<String>,
    /// Optional metadata query expression.
    filter: Option<String>,
    /// Whether prerelease versions participate in the result.
    include_prerelease: bool,
    /// Optional page-size limit.
    limit: Option<i32>,
    /// Optional opaque continuation cursor.
    cursor: Option<String>,
    /// Optional page order: `registration_asc` or `version_desc`.
    order: Option<String>,
}

/// Normalizes the public Python list boundary before registry access.
impl RegistryListQuery {
    /// Parse and validate one Python registry `list` keyword mapping.
    ///
    /// # Errors
    ///
    /// Returns a Python type error for unknown keywords or values that do not
    /// match the public string, boolean, or integer shapes.
    fn from_kwargs(kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        if let Some(kwargs) = kwargs {
            for (key, _) in kwargs {
                let key = key.extract::<String>()?;
                if !matches!(
                    key.as_str(),
                    "name"
                        | "version_range"
                        | "status"
                        | "filter"
                        | "include_prerelease"
                        | "limit"
                        | "cursor"
                        | "order"
                ) {
                    return Err(pyo3::exceptions::PyTypeError::new_err(format!(
                        "list() got an unexpected keyword argument '{key}'"
                    )));
                }
            }
        }
        Ok(Self {
            name: RegistryGetQuery::optional_string(kwargs, "name")?,
            version_range: RegistryGetQuery::optional_string(kwargs, "version_range")?,
            status: RegistryGetQuery::optional_string(kwargs, "status")?,
            filter: RegistryGetQuery::optional_string(kwargs, "filter")?,
            include_prerelease: RegistryGetQuery::optional_bool(kwargs, "include_prerelease")?
                .unwrap_or(false),
            limit: Self::optional_i32(kwargs, "limit")?,
            cursor: RegistryGetQuery::optional_string(kwargs, "cursor")?,
            order: RegistryGetQuery::optional_string(kwargs, "order")?,
        })
    }

    /// Extract an optional 32-bit integer keyword.
    ///
    /// # Errors
    ///
    /// Returns a Python extraction error when a present non-`None` value is
    /// not representable as an `i32`.
    fn optional_i32(kwargs: Option<&Bound<'_, PyDict>>, name: &str) -> PyResult<Option<i32>> {
        let Some(value) = kwargs
            .map(|values| values.get_item(name))
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        if value.is_none() {
            return Ok(None);
        }
        value.extract().map(Some)
    }
}

/// Owned typed arguments shared by Data and Model registry lookups.
///
/// `PyO3` collects keyword-only arguments into one dictionary so the public
/// bindings can preserve their stable call shape without repeated wide Rust
/// signatures. This value validates the accepted keyword set before registry
/// IO begins.
struct RegistryGetQuery {
    /// Exact server-assigned Card UID selector.
    uid: Option<String>,
    /// Card name used by a named selector.
    name: Option<String>,
    /// Exact version used by a named selector.
    version: Option<String>,
    /// Optional caller-supplied Python interface.
    interface: Option<Py<PyAny>>,
}

/// Normalizes the public Python get boundary before registry access.
impl RegistryGetQuery {
    /// Parse and validate one Python registry `get` keyword mapping.
    ///
    /// # Errors
    ///
    /// Returns a Python type error for unknown keywords or values that do not
    /// match the public string, boolean, or object shapes.
    fn from_kwargs(kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        if let Some(kwargs) = kwargs {
            for (key, _) in kwargs {
                let key = key.extract::<String>()?;
                if !matches!(key.as_str(), "uid" | "name" | "version" | "interface") {
                    return Err(pyo3::exceptions::PyTypeError::new_err(format!(
                        "get() got an unexpected keyword argument '{key}'"
                    )));
                }
            }
        }
        Ok(Self {
            uid: Self::optional_string(kwargs, "uid")?,
            name: Self::optional_string(kwargs, "name")?,
            version: Self::optional_string(kwargs, "version")?,
            interface: Self::optional_object(kwargs, "interface")?,
        })
    }

    /// Extract an optional string keyword without retaining a Python borrow.
    ///
    /// # Errors
    ///
    /// Returns a Python extraction error when a present non-`None` value is
    /// not a string.
    fn optional_string(kwargs: Option<&Bound<'_, PyDict>>, name: &str) -> PyResult<Option<String>> {
        let Some(value) = kwargs
            .map(|values| values.get_item(name))
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        if value.is_none() {
            return Ok(None);
        }
        value.extract().map(Some)
    }

    /// Extract an optional boolean keyword.
    ///
    /// # Errors
    ///
    /// Returns a Python extraction error when a present non-`None` value is
    /// not a boolean.
    fn optional_bool(kwargs: Option<&Bound<'_, PyDict>>, name: &str) -> PyResult<Option<bool>> {
        let Some(value) = kwargs
            .map(|values| values.get_item(name))
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        if value.is_none() {
            return Ok(None);
        }
        value.extract().map(Some)
    }

    /// Retain an optional arbitrary Python object beyond the dictionary borrow.
    ///
    /// # Errors
    ///
    /// Returns a Python dictionary lookup error when the mapping cannot be
    /// inspected.
    fn optional_object(
        kwargs: Option<&Bound<'_, PyDict>>,
        name: &str,
    ) -> PyResult<Option<Py<PyAny>>> {
        let Some(value) = kwargs
            .map(|values| values.get_item(name))
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        if value.is_none() {
            return Ok(None);
        }
        Ok(Some(value.unbind()))
    }
}

/// Execute one normalized registry list request, optionally for one kind,
/// without holding the GIL.
///
/// # Errors
///
/// Returns validation errors for malformed filters and Wyrd transport errors
/// when the server request fails.
fn list_registry(
    py: Python<'_>,
    registry: &Cards,
    kind: Option<CardKind>,
    query: RegistryListQuery,
) -> CardPyResult<PyCardList> {
    let request = ListCardsRequest {
        kind,
        name: query.name.as_deref().map(parse_name).transpose()?,
        version_range: query.version_range,
        status: query
            .status
            .as_deref()
            .map(parse_lifecycle_status)
            .transpose()?,
        filter: query
            .filter
            .as_deref()
            .map(MetadataQuery::parse)
            .transpose()
            .map_err(WyrdPyError::from)?,
        include_prerelease: query.include_prerelease,
        limit: query.limit,
        cursor: query.cursor,
        order: query.order.as_deref().map(parse_list_order).transpose()?,
    };
    crate::trace::block_on(py, registry.list(request))
        .map(PyCardList::from)
        .map_err(WyrdPyError::from)
}

/// Resolves the latest declared version of one named Card of `kind`.
///
/// The name is validated before IO; the registry call runs detached
/// from the GIL on the shared runtime.
///
/// # Errors
///
/// Returns a validation error for an invalid name, and the registry's
/// not-found, authorization, or transport error otherwise.
fn resolve_latest_registry(
    py: Python<'_>,
    registry: &Cards,
    kind: CardKind,
    name: &str,
) -> CardPyResult<CardRefPy> {
    let name = parse_name(name)?;
    crate::trace::block_on(py, registry.resolve_latest(kind, name))
        .map(CardRefPy)
        .map_err(WyrdPyError::from)
}

/// Soft-deletes the one Card a typed view's selector names.
///
/// Deletion runs detached from the GIL.
///
/// # Errors
///
/// Returns the registry's not-found, authorization, or transport error.
fn delete_registry(py: Python<'_>, registry: &Cards, selector: CardSelector) -> CardPyResult<()> {
    crate::trace::block_on(py, registry.delete(selector)).map_err(WyrdPyError::from)
}

/// Declares a holder through a typed registry view, enforcing its kind.
///
/// # Errors
///
/// As [`registry::PythonCardRegistry::declare_typed`].
fn declare_view_card(
    py: Python<'_>,
    registry: &Cards,
    card: &Bound<'_, PyAny>,
    version_bump: Option<&Bound<'_, PyAny>>,
    save_args: Option<&Bound<'_, PyAny>>,
    kind: &CardKind,
) -> CardPyResult<PyDeclarationReceipt> {
    PythonCardRegistry::new(registry).declare_typed(py, card, version_bump, save_args, kind)
}

#[pymethods]
impl PyDataCardRegistry {
    /// Declare a `DataCard` and upload its saved data artifacts.
    ///
    /// The caller-owned card receives the server-assigned identity after the
    /// operation completes. `save_args` is forwarded to the card's data
    /// interface and is not stored as registry metadata.
    ///
    /// # Arguments
    /// * `card` - `DataCard` to declare.
    /// * `version_bump` - Version intent. Defaults to server-compatible `VersionBump.Patch`.
    /// * `save_args` - Optional `DataSaveArgs` for the data interface.
    ///
    /// # Returns
    /// A receipt for the completed declaration.
    ///
    /// # Errors
    /// Returns a Wyrd error when the interface, serialization, artifact upload,
    /// validation, or server completion fails.
    #[pyo3(signature = (card, version_bump=None, save_args=None))]
    fn declare(
        &self,
        py: Python<'_>,
        card: &Bound<'_, PyAny>,
        version_bump: Option<&Bound<'_, PyAny>>,
        save_args: Option<&Bound<'_, PyAny>>,
    ) -> CardPyResult<PyDeclarationReceipt> {
        declare_view_card(
            py,
            self.inner.get(py)?,
            card,
            version_bump,
            save_args,
            &CardKind::Data,
        )
    }

    /// List metadata-only `DataCard` summaries.
    ///
    /// The result contains identity, hashes, lifecycle status, and exact
    /// references. It does not download Card envelopes or data artifacts.
    /// Use `get` for the full holder.
    ///
    /// # Arguments
    /// * `name` - Optional name filter.
    /// * `version_range` - Optional semantic-version range.
    /// * `status` - Optional lifecycle status filter.
    /// * `filter` - Optional metadata query expression.
    /// * `include_prerelease` - Include pre-release versions.
    /// * `limit` - Maximum number of summaries in this page.
    /// * `cursor` - Opaque cursor returned by a previous page.
    ///
    /// # Returns
    /// A cursor-paginated `CardList`.
    ///
    /// # Errors
    /// Returns a Wyrd error when a filter, version range, or server request is
    /// invalid.
    #[pyo3(signature = (**kwargs))]
    fn list(&self, py: Python<'_>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<PyCardList> {
        Ok(list_registry(
            py,
            self.inner.get(py)?,
            Some(CardKind::Data),
            RegistryListQuery::from_kwargs(kwargs)?,
        )?)
    }

    /// Resolve the latest `DataCard` reference for a name.
    ///
    /// This returns identity only. Call `get(uid=reference.uid)` for the
    /// complete card envelope.
    ///
    /// # Arguments
    /// * `name` - Card name.
    ///
    /// # Returns
    /// The latest exact `CardRef` selected by the server.
    ///
    /// # Errors
    /// Returns a Wyrd error when the identity is invalid or no matching Card
    /// exists.
    #[pyo3(signature = (*, name))]
    fn resolve_latest(&self, py: Python<'_>, name: &str) -> CardPyResult<CardRefPy> {
        resolve_latest_registry(py, self.inner.get(py)?, CardKind::Data, name)
    }

    /// Delete a declared `DataCard` and its stored artifacts.
    ///
    /// Provide `uid` for an exact deletion. Otherwise provide `name` and the
    /// exact `version`.
    ///
    /// Pass `card_ref` alone for an exact deletion instead.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef`, used alone in place of the fields below.
    /// * `uid` - Exact server-assigned UID.
    /// * `name` - Card name, required when `uid` is omitted.
    /// * `version` - Exact version.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is invalid, the Card is not
    /// found, or deletion is rejected.
    #[pyo3(signature = (card_ref=None, *, uid=None, name=None, version=None))]
    fn delete(
        &self,
        py: Python<'_>,
        card_ref: Option<PyRef<'_, CardRefPy>>,
        uid: Option<&str>,
        name: Option<&str>,
        version: Option<&str>,
    ) -> CardPyResult<()> {
        let card_ref = card_ref.as_ref().map(|card_ref| &card_ref.0);
        let selector = selector_for_kind(CardKind::Data, card_ref, uid, name, version)?;
        delete_registry(py, self.inner.get(py)?, selector)
    }

    /// Retrieve and validate one complete `DataCard` envelope.
    ///
    /// Pass `uid` for an exact lookup. Without `uid`, `name` is
    /// required; omitting `version` selects the latest resolved version. A
    /// custom data interface must be supplied when the serialized Card uses
    /// one. `get` downloads no artifacts; the returned holder is unloaded.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef`, used alone in place of `uid`,
    ///   `name`, and `version`.
    /// * `uid` - Exact server-assigned UID. It takes precedence over the named
    ///   selector; supplied identity fields are checked against the result.
    /// * `name` - Card name, required when `uid` is omitted.
    /// * `version` - Exact version, or latest when omitted.
    /// * `interface` - Built-in or custom `DataInterface` instance/class used
    ///   to rebuild the Python interface from Card metadata.
    ///
    /// # Returns
    /// A native `DataCard` populated from server-stored Card JSON.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is invalid, the Card is not
    /// found, the envelope fails validation, or a required custom interface is
    /// missing.
    #[pyo3(signature = (card_ref=None, **kwargs))]
    fn get(
        &self,
        py: Python<'_>,
        card_ref: Option<PyRef<'_, CardRefPy>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<DataCard> {
        let query = RegistryGetQuery::from_kwargs(kwargs)?;
        let selector = selector_for_kind(
            CardKind::Data,
            card_ref.as_ref().map(|card_ref| &card_ref.0),
            query.uid.as_deref(),
            query.name.as_deref(),
            query.version.as_deref(),
        )?;
        let envelope = download_card(py, self.inner.get(py)?, selector)?;
        let mut card = DataCard::from_card(envelope).map_err(WyrdPyError::from)?;
        card.hydrate_interface(
            py,
            query.interface.as_ref().map(|interface| interface.bind(py)),
        )?;
        Ok(card)
    }
}

#[pymethods]
impl PyModelCardRegistry {
    /// Declare a `ModelCard` and upload its saved model artifacts.
    ///
    /// The caller-owned card receives the server-assigned identity after the
    /// operation completes. `save_args` is forwarded to the model interface.
    ///
    /// # Arguments
    /// * `card` - `ModelCard` to declare.
    /// * `version_bump` - Version intent. Defaults to server-compatible `VersionBump.Patch`.
    /// * `save_args` - Optional `ModelSaveArgs` for the model interface.
    ///
    /// # Returns
    /// A receipt for the completed declaration.
    ///
    /// # Errors
    /// Returns a Wyrd error when the interface, serialization, artifact upload,
    /// validation, or server completion fails.
    #[pyo3(signature = (card, version_bump=None, save_args=None))]
    fn declare(
        &self,
        py: Python<'_>,
        card: &Bound<'_, PyAny>,
        version_bump: Option<&Bound<'_, PyAny>>,
        save_args: Option<&Bound<'_, PyAny>>,
    ) -> CardPyResult<PyDeclarationReceipt> {
        declare_view_card(
            py,
            self.inner.get(py)?,
            card,
            version_bump,
            save_args,
            &CardKind::Model,
        )
    }

    /// List metadata-only `ModelCard` summaries.
    ///
    /// This operation does not fetch model bytes. Use `get` for the full
    /// envelope and `ModelCard.load` for artifact hydration.
    ///
    /// # Arguments
    /// * `name` - Optional name filter.
    /// * `version_range` - Optional semantic-version range.
    /// * `status` - Optional lifecycle status filter.
    /// * `filter` - Optional metadata query expression.
    /// * `include_prerelease` - Include pre-release versions.
    /// * `limit` - Maximum number of summaries in this page.
    /// * `cursor` - Opaque cursor returned by a previous page.
    ///
    /// # Returns
    /// A cursor-paginated `CardList`.
    ///
    /// # Errors
    /// Returns a Wyrd error when a filter, version range, or server request is
    /// invalid.
    #[pyo3(signature = (**kwargs))]
    fn list(&self, py: Python<'_>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<PyCardList> {
        Ok(list_registry(
            py,
            self.inner.get(py)?,
            Some(CardKind::Model),
            RegistryListQuery::from_kwargs(kwargs)?,
        )?)
    }

    /// Resolve the latest `ModelCard` reference for a name.
    ///
    /// This returns identity only. Call `get(uid=reference.uid)` for the
    /// complete card envelope.
    ///
    /// # Arguments
    /// * `name` - Card name.
    ///
    /// # Returns
    /// The latest exact `CardRef` selected by the server.
    ///
    /// # Errors
    /// Returns a Wyrd error when the identity is invalid or no matching Card
    /// exists.
    #[pyo3(signature = (*, name))]
    fn resolve_latest(&self, py: Python<'_>, name: &str) -> CardPyResult<CardRefPy> {
        resolve_latest_registry(py, self.inner.get(py)?, CardKind::Model, name)
    }

    /// Delete a declared `ModelCard` and its stored artifacts.
    ///
    /// Provide `uid` for an exact deletion. Otherwise provide `name` and the
    /// exact `version`.
    ///
    /// Pass `card_ref` alone for an exact deletion instead.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef`, used alone in place of the fields below.
    /// * `uid` - Exact server-assigned UID.
    /// * `name` - Card name, required when `uid` is omitted.
    /// * `version` - Exact version.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is invalid, the Card is not
    /// found, or deletion is rejected.
    #[pyo3(signature = (card_ref=None, *, uid=None, name=None, version=None))]
    fn delete(
        &self,
        py: Python<'_>,
        card_ref: Option<PyRef<'_, CardRefPy>>,
        uid: Option<&str>,
        name: Option<&str>,
        version: Option<&str>,
    ) -> CardPyResult<()> {
        let card_ref = card_ref.as_ref().map(|card_ref| &card_ref.0);
        let selector = selector_for_kind(CardKind::Model, card_ref, uid, name, version)?;
        delete_registry(py, self.inner.get(py)?, selector)
    }

    /// Retrieve and validate one complete `ModelCard` envelope.
    ///
    /// Pass `uid` for an exact lookup. Without `uid`, `name` is
    /// required; omitting `version` selects the latest resolved version. A
    /// custom model interface must be supplied when the serialized Card
    /// cannot rebuild one from built-in metadata. `get` downloads no
    /// artifacts; the returned holder is unloaded.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef`, used alone in place of `uid`,
    ///   `name`, and `version`.
    /// * `uid` - Exact server-assigned UID. It takes precedence over the named
    ///   selector.
    /// * `name` - Card name, required when `uid` is omitted.
    /// * `version` - Exact version, or latest when omitted.
    /// * `interface` - Built-in or custom `ModelInterface` instance/class used
    ///   to rebuild the Python interface from Card metadata.
    ///
    /// # Returns
    /// A native `ModelCard` populated from server-stored Card JSON.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is invalid, the Card is not
    /// found, the envelope fails validation, or a required custom interface is
    /// missing.
    #[pyo3(signature = (card_ref=None, **kwargs))]
    fn get(
        &self,
        py: Python<'_>,
        card_ref: Option<PyRef<'_, CardRefPy>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<ModelCard> {
        let query = RegistryGetQuery::from_kwargs(kwargs)?;
        let selector = selector_for_kind(
            CardKind::Model,
            card_ref.as_ref().map(|card_ref| &card_ref.0),
            query.uid.as_deref(),
            query.name.as_deref(),
            query.version.as_deref(),
        )?;
        let envelope = download_card(py, self.inner.get(py)?, selector)?;
        let mut card = ModelCard::from_card(envelope).map_err(WyrdPyError::from)?;
        card.hydrate_interface(
            py,
            query.interface.as_ref().map(|interface| interface.bind(py)),
        )?;
        Ok(card)
    }
}

#[pymethods]
impl PyPromptCardRegistry {
    /// Declare a `PromptCard` and update its server identity.
    ///
    /// Prompt cards have no artifact save arguments. Declaration persists the
    /// serialized prompt Card and waits for server completion.
    ///
    /// # Arguments
    /// * `card` - `PromptCard` to declare.
    /// * `version_bump` - Version intent. Defaults to server-compatible `VersionBump.Patch`.
    ///
    /// # Returns
    /// A receipt for the completed declaration.
    ///
    /// # Errors
    /// Returns a Wyrd error when serialization, validation, upload, or server
    /// completion fails.
    #[pyo3(signature = (card, version_bump=None))]
    fn declare(
        &self,
        py: Python<'_>,
        card: &Bound<'_, PyAny>,
        version_bump: Option<&Bound<'_, PyAny>>,
    ) -> CardPyResult<PyDeclarationReceipt> {
        declare_view_card(
            py,
            self.inner.get(py)?,
            card,
            version_bump,
            None,
            &CardKind::Prompt,
        )
    }

    /// List metadata-only `PromptCard` summaries.
    ///
    /// # Arguments
    /// * `name` - Optional name filter.
    /// * `version_range` - Optional semantic-version range.
    /// * `status` - Optional lifecycle status filter.
    /// * `filter` - Optional metadata query expression.
    /// * `include_prerelease` - Include pre-release versions.
    /// * `limit` - Maximum number of summaries in this page.
    /// * `cursor` - Opaque cursor returned by a previous page.
    ///
    /// # Returns
    /// A cursor-paginated `CardList`. It contains metadata only.
    ///
    /// # Errors
    /// Returns a Wyrd error when a filter, version range, or server request is
    /// invalid.
    #[pyo3(signature = (**kwargs))]
    fn list(&self, py: Python<'_>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<PyCardList> {
        Ok(list_registry(
            py,
            self.inner.get(py)?,
            Some(CardKind::Prompt),
            RegistryListQuery::from_kwargs(kwargs)?,
        )?)
    }

    /// Resolve the latest `PromptCard` reference for a name.
    ///
    /// This returns identity only. Call `get(uid=reference.uid)` for the
    /// complete prompt Card.
    ///
    /// # Arguments
    /// * `name` - Card name.
    ///
    /// # Returns
    /// The latest exact `CardRef` selected by the server.
    ///
    /// # Errors
    /// Returns a Wyrd error when the identity is invalid or no matching Card
    /// exists.
    #[pyo3(signature = (*, name))]
    fn resolve_latest(&self, py: Python<'_>, name: &str) -> CardPyResult<CardRefPy> {
        resolve_latest_registry(py, self.inner.get(py)?, CardKind::Prompt, name)
    }

    /// Delete a declared `PromptCard` and its stored Card envelope.
    ///
    /// Provide `uid` for an exact deletion. Otherwise provide `name` and the
    /// exact `version`.
    ///
    /// Pass `card_ref` alone for an exact deletion instead.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef`, used alone in place of the fields below.
    /// * `uid` - Exact server-assigned UID.
    /// * `name` - Card name, required when `uid` is omitted.
    /// * `version` - Exact version.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is invalid, the Card is not
    /// found, or deletion is rejected.
    #[pyo3(signature = (card_ref=None, *, uid=None, name=None, version=None))]
    fn delete(
        &self,
        py: Python<'_>,
        card_ref: Option<PyRef<'_, CardRefPy>>,
        uid: Option<&str>,
        name: Option<&str>,
        version: Option<&str>,
    ) -> CardPyResult<()> {
        let card_ref = card_ref.as_ref().map(|card_ref| &card_ref.0);
        let selector = selector_for_kind(CardKind::Prompt, card_ref, uid, name, version)?;
        delete_registry(py, self.inner.get(py)?, selector)
    }

    /// Retrieve and validate one complete `PromptCard` envelope.
    ///
    /// Pass `uid` for an exact lookup. Without `uid`, `name` is
    /// required; omitting `version` selects the latest resolved version.
    /// Prompt cards do not have a separate artifact hydration step.
    ///
    /// # Arguments
    /// * `card_ref` - Exact `CardRef`, used alone in place of `uid`,
    ///   `name`, and `version`.
    /// * `uid` - Exact server-assigned UID. It takes precedence over the named
    ///   selector.
    /// * `name` - Card name, required when `uid` is omitted.
    /// * `version` - Exact version, or latest when omitted.
    ///
    /// # Returns
    /// A native `PromptCard` populated from server-stored Card JSON.
    ///
    /// # Errors
    /// Returns a Wyrd error when the selector is invalid, the Card is not
    /// found, or the envelope fails validation.
    #[pyo3(signature = (card_ref=None, *, uid=None, name=None, version=None))]
    fn get(
        &self,
        py: Python<'_>,
        card_ref: Option<PyRef<'_, CardRefPy>>,
        uid: Option<&str>,
        name: Option<&str>,
        version: Option<&str>,
    ) -> CardPyResult<PromptCard> {
        let card_ref = card_ref.as_ref().map(|card_ref| &card_ref.0);
        let selector = selector_for_kind(CardKind::Prompt, card_ref, uid, name, version)?;
        let envelope = download_card(py, self.inner.get(py)?, selector)?;
        let mut card = PromptCard::from_card(envelope)?;
        card.hydrate_prompt(py)?;
        Ok(card)
    }
}

/// Saved Python holder state awaiting native manifest construction.
struct SavedPythonCard {
    /// Validated envelope carrying one coherent server-native version intent.
    envelope: PythonCardEnvelope,
    /// Private workspace containing the holder's serialized payload.
    tempdir: TempDir,
}

/// Holder envelope plus its server-native authored version intent.
struct SavedCardEnvelope {
    /// Serialized holder envelope after its Python save callback completes.
    json: String,
    /// Exact pin, declaration scope, or auto-versioning intent.
    version: Option<VersionSpec>,
}

/// Declaration input whose manifest paths are confined to its retained workspace.
struct PreparedPythonCard {
    /// Native input whose artifact sources were derived from `tempdir`.
    input: DeclarationInput,
    /// Workspace retained until hashing, upload, and completion finish.
    tempdir: TempDir,
}

/// Establishes and exposes the native declaration preparation invariant.
impl PreparedPythonCard {
    /// Build and validate the native manifest for one saved Python holder.
    ///
    /// This constructor establishes the invariant that every artifact source
    /// in `input` lives beneath the retained `tempdir`. It performs recursive
    /// filesystem hashing and must therefore run outside the Python GIL.
    ///
    /// # Errors
    /// Returns a stable loader-manifest error when a saved path is unsafe,
    /// unreadable, or cannot be hashed.
    fn new(saved: SavedPythonCard) -> CardPyResult<Self> {
        let root = saved.tempdir.path();
        let manifest = wyrd_loader::build_artifact_manifest(root, "card.json")
            .map_err(|error| loader_manifest_error(&error))?;
        Ok(Self {
            input: DeclarationInput {
                submissions: vec![wyrd_spec::registry::CardSubmission {
                    api_version: saved.envelope.api_version,
                    kind: saved.envelope.kind,
                    metadata: saved.envelope.metadata,
                    spec: saved.envelope.spec,
                    artifacts: manifest.entries,
                }],
                artifact_sources: manifest.sources,
                repository: None,
            },
            tempdir: saved.tempdir,
        })
    }
}

/// Card envelope serialized by a Python holder, before its spec is typed.
///
/// Only the shared envelope fields are validated here; the spec stays raw JSON
/// until the kind-specific native workflow parses it.
#[derive(serde::Deserialize)]
struct PythonCardEnvelope {
    /// Declared envelope API version, rejected by serde when unsupported.
    #[serde(rename = "apiVersion")]
    api_version: ApiVersion,
    /// Declared Card kind, checked against the holder's own kind.
    kind: CardKind,
    /// Caller-authored identity and labels.
    metadata: Metadata,
    /// Kind-specific spec, parsed later by the native workflow.
    spec: Value,
}

/// Save one Python Card holder into a native declaration input and await the
/// server receipt before mutating the caller-owned identity.
///
/// Exact metadata pins are mutually exclusive with an explicitly supplied
/// version bump; omitted bumps use the server-compatible Patch default.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when the holder is not a
/// registrable kind or does not match a typed registry's kind, plus local
/// save, manifest, transport, or server completion errors. The holder is
/// stamped only after a successful receipt.
fn declare_python_card(
    py: Python<'_>,
    registry: &Cards,
    card: &Bound<'_, PyAny>,
    version_bump: Option<&Bound<'_, PyAny>>,
    save_args: Option<&Bound<'_, PyAny>>,
    expected_kind: Option<&CardKind>,
) -> CardPyResult<PyDeclarationReceipt> {
    let kind = holder_kind(card)?;
    if let Some(expected) = expected_kind
        && expected != &kind
    {
        return Err(WyrdPyError::from(WyrdError::RegistryInvalidCardSpec {
            message: format!(
                "typed registry expects {}, got {}",
                expected.wire_name(),
                kind.wire_name()
            ),
            details: serde_json::json!({
                "expected_kind": expected.wire_name(),
                "actual_kind": kind.wire_name(),
            }),
        }));
    }
    let bump_supplied = version_bump.is_some();
    let bump = version_bump
        .map(parse_version_bump)
        .transpose()?
        .unwrap_or(VersionBump::Patch);
    let saved = save_python_card(py, card, save_args, &kind, bump, bump_supplied)?;
    let caller = crate::trace::active_trace_context(py);
    let receipt = py
        .detach(move || {
            let prepared = PreparedPythonCard::new(saved)?;
            let _keep_alive = &prepared.tempdir;
            wyrd_runtime::runtime()
                .block_on(wyrd_client::transport::trace::with_caller_trace(
                    caller,
                    registry.declare(&prepared.input),
                ))
                .map_err(WyrdPyError::from)
        })
        .map(PyDeclarationReceipt::from)?;
    stamp_python_holder(card, &receipt.inner.root)?;
    Ok(receipt)
}

/// Run the Python holder callback and normalize its server-native envelope.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when the envelope's kind or
/// `apiVersion` disagrees with the holder, `WYRD_REGISTRY_400_INVALID_VERSION_BLOCK`
/// when the authored version is malformed or an exact pin is combined with an
/// explicit bump, and Python extraction, local save, or serialization errors.
/// No hashing or remote operation is started here.
fn save_python_card(
    py: Python<'_>,
    card: &Bound<'_, PyAny>,
    save_args: Option<&Bound<'_, PyAny>>,
    kind: &CardKind,
    bump: VersionBump,
    bump_supplied: bool,
) -> CardPyResult<SavedPythonCard> {
    let tempdir = tempdir().map_err(|error| WyrdPyError::Io(error.to_string()))?;
    let root = tempdir.path().to_path_buf();
    let saved_envelope = match kind {
        CardKind::Data => {
            let save_kwargs = extract_data_save_args(py, save_args)?;
            let mut holder = card
                .extract::<PyRefMut<'_, DataCard>>()
                .map_err(|error| WyrdPyError::Python(error.to_string()))?;
            let authored = declaration_version(&holder.version)?;
            let original = holder.version.clone();
            holder.version = local_save_version(authored.as_ref());
            let result = holder
                .save(
                    py,
                    root.clone(),
                    save_kwargs.as_ref().map(|value| value.bind(py)),
                )
                .and_then(|()| holder.model_dump_json());
            holder.version = original;
            SavedCardEnvelope {
                json: result?,
                version: authored,
            }
        }
        CardKind::Model => {
            let save_kwargs = extract_model_save_args(py, save_args)?;
            let mut holder = card
                .extract::<PyRefMut<'_, ModelCard>>()
                .map_err(|error| WyrdPyError::Python(error.to_string()))?;
            let authored = declaration_version(&holder.version)?;
            let original = holder.version.clone();
            holder.version = local_save_version(authored.as_ref());
            let result = holder
                .save(
                    py,
                    root.clone(),
                    save_kwargs.as_ref().map(|value| value.bind(py)),
                )
                .and_then(|()| holder.model_dump_json());
            holder.version = original;
            SavedCardEnvelope {
                json: result?,
                version: authored,
            }
        }
        CardKind::Prompt => {
            if save_args.is_some() {
                return Err(WyrdPyError::validation(
                    "PromptCard declaration does not accept save_args",
                ));
            }
            let mut holder = card
                .extract::<PyRefMut<'_, PromptCard>>()
                .map_err(|error| WyrdPyError::Python(error.to_string()))?;
            let authored = declaration_version(&holder.version)?;
            let original = holder.version.clone();
            holder.version = local_save_version(authored.as_ref());
            let result = holder
                .save(root.join("card.json"))
                .and_then(|()| holder.model_dump_json());
            holder.version = original;
            SavedCardEnvelope {
                json: result?,
                version: authored,
            }
        }
        _ => {
            return Err(WyrdPyError::from(WyrdError::registry_invalid_card_spec(
                "Cards.register supports DataCard, ModelCard, and PromptCard",
            )));
        }
    };

    let mut envelope: PythonCardEnvelope = serde_json::from_str(&saved_envelope.json)?;
    envelope.metadata.version = saved_envelope.version;
    if envelope.api_version.as_str() != ApiVersion::V1 || &envelope.kind != kind {
        return Err(WyrdPyError::from(WyrdError::registry_invalid_card_spec(
            "card envelope kind or apiVersion does not match the native holder",
        )));
    }
    let exact_pin = envelope
        .metadata
        .version
        .as_ref()
        .is_some_and(VersionSpec::is_pin);
    if bump_supplied && exact_pin {
        return Err(WyrdPyError::from(WyrdError::RegistryInvalidVersionBlock {
            message: "version_bump cannot be combined with an exact metadata.version pin; use a scope or omit version".to_owned(),
            details: serde_json::json!({ "field": "version_bump" }),
        }));
    }
    envelope.metadata.uid = None;
    envelope.metadata.spec_hash = None;
    envelope.metadata.artifact_hash = None;
    envelope.metadata.bump = (!exact_pin).then_some(bump);

    Ok(SavedPythonCard { envelope, tempdir })
}

/// Parse one Python holder's authored declaration version.
///
/// An empty value selects server auto-versioning. Exact triples remain pins;
/// one- and two-component values remain declaration scopes.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_INVALID_VERSION_BLOCK` when `value` is not a
/// supported declaration version shape.
fn declaration_version(value: &str) -> CardPyResult<Option<VersionSpec>> {
    if value.is_empty() {
        return Ok(None);
    }
    VersionSpec::parse(value).map(Some).map_err(|error| {
        WyrdPyError::from(WyrdError::RegistryInvalidVersionBlock {
            message: format!("invalid card version: {error}"),
            details: serde_json::json!({ "field": "metadata.version" }),
        })
    })
}

/// Return an exact placeholder accepted by local Card serialization.
///
/// The placeholder is never submitted. [`save_python_card`] restores the
/// authored [`VersionSpec`] after the Python callback and local write finish.
fn local_save_version(version: Option<&VersionSpec>) -> String {
    match version {
        Some(VersionSpec::Pin(pin)) => pin.to_string(),
        Some(VersionSpec::Scope(scope)) => {
            let body = scope
                .as_str()
                .strip_prefix(['^', '~'])
                .unwrap_or(scope.as_str());
            match body.matches('.').count() {
                0 => format!("{body}.0.0"),
                1 => format!("{body}.0"),
                _ => body.to_owned(),
            }
        }
        None => wyrd_semver::seed_version().to_string(),
    }
}

/// Extracts `DataSaveArgs` into the dictionary the data interface receives.
///
/// # Errors
///
/// Returns a validation error when a value is supplied that is not `DataSaveArgs`.
fn extract_data_save_args(
    py: Python<'_>,
    value: Option<&Bound<'_, PyAny>>,
) -> CardPyResult<Option<Py<PyDict>>> {
    value
        .map(|value| {
            value
                .extract::<PyRef<'_, PyDataSaveArgs>>()
                .map(|args| args.to_dict(py))
                .map_err(|_| WyrdPyError::validation("DataCard registration requires DataSaveArgs"))
        })
        .transpose()
}

/// Extracts `ModelSaveArgs` into the dictionary the model interface receives.
///
/// # Errors
///
/// Returns a validation error when a value is supplied that is not `ModelSaveArgs`.
fn extract_model_save_args(
    py: Python<'_>,
    value: Option<&Bound<'_, PyAny>>,
) -> CardPyResult<Option<Py<PyDict>>> {
    value
        .map(|value| {
            value
                .extract::<PyRef<'_, PyModelSaveArgs>>()
                .map(|args| args.to_dict(py))
                .map_err(|_| {
                    WyrdPyError::validation("ModelCard registration requires ModelSaveArgs")
                })
        })
        .transpose()
}

/// Fetches and validates one Card envelope, detached from the GIL.
///
/// # Errors
///
/// Returns the registry's not-found, validation, authorization, or transport error.
fn download_card(py: Python<'_>, registry: &Cards, selector: CardSelector) -> CardPyResult<Card> {
    crate::trace::block_on(py, registry.get(selector)).map_err(WyrdPyError::from)
}

/// Writes the server-resolved identity back onto the caller-owned holder.
///
/// Called only after declaration completes, so a failed declaration never
/// mutates the holder.
///
/// # Errors
///
/// Returns a validation error when the reference has no UID, and the Python
/// error raised by any attribute assignment.
fn stamp_python_holder(card: &Bound<'_, PyAny>, card_ref: &CardRef) -> CardPyResult<()> {
    let uid = card_ref.uid.as_ref().ok_or_else(|| {
        WyrdPyError::validation("registration response did not contain a Card UID")
    })?;
    card.setattr("uid", uid.to_string())?;
    card.setattr("version", card_ref.version.to_string())?;
    card.setattr("name", card_ref.name.to_string())?;
    Ok(())
}

/// Classifies a Python holder as a registrable Data, Model, or Prompt Card.
///
/// # Errors
///
/// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for any other object,
/// including an Agent holder, which this registry cannot declare.
fn holder_kind(card: &Bound<'_, PyAny>) -> CardPyResult<CardKind> {
    if card.is_instance_of::<DataCard>() {
        Ok(CardKind::Data)
    } else if card.is_instance_of::<ModelCard>() {
        Ok(CardKind::Model)
    } else if card.is_instance_of::<PromptCard>() {
        Ok(CardKind::Prompt)
    } else {
        Err(WyrdPyError::from(WyrdError::registry_invalid_card_spec(
            "Cards.register requires a wyrd DataCard, ModelCard, or PromptCard",
        )))
    }
}

/// Extracts a native version bump from a Python `VersionBump`.
///
/// # Errors
///
/// Returns a validation error when the value is not a `VersionBump`.
fn parse_version_bump(value: &Bound<'_, PyAny>) -> CardPyResult<VersionBump> {
    value
        .extract::<PyRef<'_, PyVersionBump>>()
        .map(|bump| bump.as_native())
        .map_err(|_| WyrdPyError::validation("version_bump must be a VersionBump"))
}

/// Builds a registry selector from a `CardRef`, a UID, or a name.
///
/// A `CardRef` stands alone as an exact selector and must name `kind`. A UID
/// takes precedence over a name; a supplied name then becomes an identity
/// assertion the server checks. Without a UID the name is required. An
/// optional version narrows either selector.
///
/// # Errors
///
/// Returns a validation error for a `CardRef` of another kind or combined
/// with any other selector field, a missing name, or any invalid UID, name,
/// or version.
fn selector_for_kind(
    kind: CardKind,
    card_ref: Option<&CardRef>,
    uid: Option<&str>,
    name: Option<&str>,
    version: Option<&str>,
) -> CardPyResult<CardSelector> {
    if let Some(card_ref) = card_ref {
        if uid.is_some() || name.is_some() || version.is_some() {
            return Err(invalid_selector(
                "card_ref",
                "pass card_ref alone, without uid, name, or version",
            ));
        }
        if card_ref.kind != kind {
            return Err(invalid_selector(
                "card_ref",
                format!(
                    "expected a {} CardRef, got {}",
                    kind.wire_name(),
                    card_ref.kind.wire_name()
                ),
            ));
        }
        return Ok(CardSelector::exact(card_ref.clone()));
    }
    if let Some(uid) = uid {
        let uid = CardUid::new(uid).map_err(|error| invalid_selector("uid", error.to_string()))?;
        let selector = CardSelector::uid(kind, uid)
            .with_identity_assertions(name.map(parse_name).transpose()?);
        return version
            .map(parse_version)
            .transpose()?
            .map_or(Ok(selector.clone()), |version| {
                Ok(selector.with_version(version))
            });
    }

    let name = name
        .ok_or_else(|| invalid_selector("name", "name is required when uid is not provided"))
        .and_then(parse_name)?;
    let selector = CardSelector::named(kind, name);
    version
        .map(parse_version)
        .transpose()?
        .map_or(Ok(selector.clone()), |version| {
            Ok(selector.with_version(version))
        })
}

/// Parses a `Kind` member or a native kind wire name into a `CardKind`.
///
/// A `Kind` member is read through its `name` wire-name getter, so both input
/// forms resolve through the same native-kind table.
///
/// # Errors
///
/// Returns a validation error for any other object or an unknown kind name.
fn parse_kind(value: &Bound<'_, PyAny>) -> CardPyResult<CardKind> {
    let name = match value.extract::<String>() {
        Ok(name) => name,
        Err(_) => value
            .getattr("name")
            .and_then(|name| name.extract::<String>())
            .map_err(|_| invalid_selector("kind", "kind must be a CardKind or kind name"))?,
    };
    CardKind::native()
        .into_iter()
        .find(|kind| kind.wire_name() == name)
        .ok_or_else(|| invalid_selector("kind", format!("unknown card kind: {name}")))
}

/// Builds the request validation error for one malformed registry selector
/// field.
///
/// Selector identity is generic across Card kinds, so these failures are
/// request validation rather than any kind's body validation; `field` names
/// the selector argument that failed.
fn invalid_selector(field: &str, reason: impl Into<String>) -> WyrdPyError {
    WyrdError::Validation {
        message: reason.into(),
        details: serde_json::json!({ "field": field }),
    }
    .into()
}

/// Validates a Card name.
///
/// # Errors
///
/// Returns a validation error carrying the name rule that failed.
fn parse_name(value: &str) -> CardPyResult<CardName> {
    CardName::new(value).map_err(|error| invalid_selector("name", error.to_string()))
}

/// Parses a version or version block used to narrow a selector.
///
/// # Errors
///
/// Returns a validation error for an unparseable version.
fn parse_version(value: &str) -> CardPyResult<VersionBlock> {
    VersionBlock::parse(value).map_err(|error| invalid_selector("version", error.to_string()))
}

/// Parses a case-insensitive lifecycle status filter.
///
/// # Errors
///
/// Returns a validation error naming the unknown status.
fn parse_lifecycle_status(value: &str) -> CardPyResult<CardLifecycleStatus> {
    serde_json::from_value(serde_json::Value::String(value.to_ascii_lowercase()))
        .map_err(|_| WyrdPyError::validation(format!("unknown Card lifecycle status: {value}")))
}

/// Parses a Python `list(order=...)` value into the wire list order.
///
/// # Errors
///
/// Returns a validation error for an order the server does not define.
fn parse_list_order(value: &str) -> CardPyResult<CardListOrder> {
    serde_json::from_value(serde_json::Value::String(value.to_owned())).map_err(|_| {
        WyrdPyError::validation(format!(
            "unknown Card list order: {value}; expected registration_asc or version_desc"
        ))
    })
}

/// Builds the exact Card reference, including UID, for a list summary.
fn card_ref_from_summary(summary: &CardSummary) -> CardRef {
    CardRef {
        kind: summary.kind.clone(),
        name: summary.name.clone(),
        version: summary.version.clone(),
        uid: Some(summary.card_uid.clone()),
    }
}

/// Returns the stable lowercase Python spelling of a lifecycle status.
fn lifecycle_status_name(status: CardLifecycleStatus) -> &'static str {
    match status {
        CardLifecycleStatus::Pending => "pending",
        CardLifecycleStatus::Active => "active",
        CardLifecycleStatus::Deprecated => "deprecated",
        CardLifecycleStatus::Failed => "failed",
        CardLifecycleStatus::Expired => "expired",
        CardLifecycleStatus::Deleted => "deleted",
    }
}

/// Returns the stable snake-case Python spelling of a registration outcome.
fn declaration_outcome_name(outcome: DeclarationOutcomeKind) -> &'static str {
    match outcome {
        DeclarationOutcomeKind::Declared => "declared",
        DeclarationOutcomeKind::IdempotentNoop => "idempotent_noop",
        DeclarationOutcomeKind::Deduplicated => "deduplicated",
    }
}

/// Projects a loader failure onto the invalid-envelope catalog error, keeping
/// its diagnostics as structured details.
fn loader_manifest_error(error: &LoadError) -> WyrdPyError {
    WyrdPyError::from(WyrdError::LoaderInvalidEnvelope {
        message: error.to_string(),
        details: serde_json::json!({ "diagnostics": &error.diagnostics }),
    })
}

/// Project a native list response into Python-visible refs, summaries, and cursor.
impl From<ListCardsResponse> for PyCardList {
    /// Convert every item into its Python wrapper while preserving order and the cursor.
    fn from(response: ListCardsResponse) -> Self {
        let refs = response
            .items
            .iter()
            .map(|item| CardRefPy(card_ref_from_summary(item)))
            .collect();
        Self {
            items: response
                .items
                .into_iter()
                .map(|inner| PyCardSummary { inner })
                .collect(),
            refs,
            next_cursor: response.next_cursor,
        }
    }
}

/// Declare the native offline-state classes on `wyrd._wyrd.state`.
///
/// The Python package exposes this native module through `wyrd.state`. During
/// extension initialisation, declaration adds the `WyrdState` runtime handle
/// first, followed by its immutable `CardEnvelope` projection. Keeping these
/// classes together ensures that a hydrated local bundle can be projected
/// without importing the server-facing card registry;
/// the declaration itself performs no bundle loading, filesystem access, or
/// network work.
///
/// # Errors
///
/// Returns a [`CardPyResult`] error when `PyO3` cannot allocate or mutate the
/// module while registering `PyWyrdState` or `PyCardEnvelope`. In
/// particular, failures from each corresponding `add_class` call (such as Python allocation errors or a duplicate/incompatible
/// class entry) are propagated unchanged to the extension initialiser.
pub fn register_state(module: &Bound<'_, PyModule>) -> CardPyResult<()> {
    module.add_class::<PyWyrdState>()?;
    module.add_class::<PyCardEnvelope>()?;
    Ok(())
}

/// Declare the client Card handle on `wyrd.cards`.
///
/// # Errors
///
/// Propagates the Python error from any failed `add_class` call, such as an
/// allocation failure or an incompatible existing class entry.
pub fn register_cards(module: &Bound<'_, PyModule>) -> CardPyResult<()> {
    module.add_class::<PyVersionBump>()?;
    module.add_class::<PyDataSaveArgs>()?;
    module.add_class::<PyModelSaveArgs>()?;
    module.add_class::<PyDataLoadArgs>()?;
    module.add_class::<PyModelLoadArgs>()?;
    module.add_class::<PyCards>()?;
    module.add_class::<PyDataCardRegistry>()?;
    module.add_class::<PyModelCardRegistry>()?;
    module.add_class::<PyPromptCardRegistry>()?;
    module.add_class::<PyCardSummary>()?;
    module.add_class::<PyCardList>()?;
    module.add_class::<PyCardInventory>()?;
    module.add_class::<PyCardLookupItem>()?;
    module.add_class::<PyRelatedCards>()?;
    module.add_class::<PyRepositoryEntry>()?;
    module.add_class::<PyRepositoryList>()?;
    module.add_class::<PyDeclarationOutcome>()?;
    module.add_class::<PyDeclarationReceipt>()?;
    module.add_class::<PyPullSummary>()?;
    Ok(())
}
