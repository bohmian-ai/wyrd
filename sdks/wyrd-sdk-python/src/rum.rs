//! `PyO3` boundary for the shared browser RUM handle.
//!
//! Each method decodes its dict or string arguments into the `wyrd_spec::rum`
//! wire types, calls [`wyrd_client::Rum`] with the GIL released, and returns
//! the server's answer as plain Python values. Validation, scoping,
//! deduplication, storage, and stack resolution stay on the server.

use pyo3::prelude::*;
use pyo3::types::PyModule;
use serde_json::Value;
use wyrd_client::Rum as NativeRum;
use wyrd_client::rum::{
    RumApplicationName, RumApplicationPage, RumApplicationWrite, RumBatch, RumRange,
    RumSourceArtifactId, RumSourceArtifactIdentity,
};
use wyrd_utils::py::{WyrdPyResult, pyobject_to_json};

use crate::operators::{decode, to_python};

/// Decode a string argument named `field` into a wire identifier.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming `field` when `value` is not a
/// valid identifier of that kind.
fn identifier<T: serde::de::DeserializeOwned>(field: &str, value: &str) -> WyrdPyResult<T> {
    decode(field, Value::String(value.to_owned()))
}

/// Decode a dict argument named `field` into a wire type.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming `field` when `value` does not
/// match the wire contract.
fn document<T: serde::de::DeserializeOwned>(
    field: &str,
    value: &Bound<'_, PyAny>,
) -> WyrdPyResult<T> {
    decode(field, pyobject_to_json(value)?)
}

/// Python-facing browser RUM handle: register applications, relay batches,
/// upload private source maps, and read sessions, errors, and performance.
///
/// Every call blocks the calling thread with the GIL released until the
/// server answers.
#[pyclass(module = "wyrd._wyrd.rum", name = "Rum")]
pub struct Rum {
    /// The one native handle every call delegates to, connected on the first
    /// server operation (or by `connect`).
    inner: crate::client::LazyConnection<NativeRum>,
}

impl Rum {
    /// Return the connected native handle, connecting it on first use.
    ///
    /// # Errors
    /// Returns the stable configuration, credential, or refused-exchange
    /// error of the shared Rust `connect`.
    fn handle(&self, py: Python<'_>) -> WyrdPyResult<&NativeRum> {
        Ok(self.inner.get(py, |client| async move {
            match client {
                Some(client) => NativeRum::connect_with(&client).await,
                None => NativeRum::connect().await,
            }
        })?)
    }
}

#[pymethods]
impl Rum {
    /// Build a RUM handle acting as `client`, performing no IO.
    ///
    /// # Arguments
    /// * `client` - The `WyrdClient` every call is sent as, or `None` for the
    ///   ambient chain.
    #[new]
    #[pyo3(signature = (client=None))]
    fn __new__(client: Option<PyRef<'_, crate::client::PyWyrdClient>>) -> Self {
        Self {
            inner: crate::client::LazyConnection::new(client.as_deref()),
        }
    }

    /// Connect a RUM handle acting as `client` now.
    ///
    /// # Errors
    /// Raises `WyrdError` with the stable configuration, credential, or
    /// refused-exchange error.
    #[staticmethod]
    #[pyo3(signature = (client=None))]
    fn connect(
        py: Python<'_>,
        client: Option<PyRef<'_, crate::client::PyWyrdClient>>,
    ) -> WyrdPyResult<Self> {
        let handle = Self::__new__(client);
        handle.handle(py)?;
        Ok(handle)
    }

    /// Create or replace application `name` from a `RumApplicationWrite` dict.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid name or document, a missing Service,
    /// a missing permission, or a failed request.
    fn put_application(
        &self,
        py: Python<'_>,
        name: &str,
        application: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let application: RumApplicationWrite = document("application", application)?;
        let stored =
            crate::trace::block_on(py, self.handle(py)?.put_application(&name, &application))?;
        to_python(py, &stored)
    }

    /// Read application `name`.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid or unknown name, a missing
    /// permission, or a failed request.
    fn application(&self, py: Python<'_>, name: &str) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let stored = crate::trace::block_on(py, self.handle(py)?.application(&name))?;
        to_python(py, &stored)
    }

    /// List one page of the caller tenant's applications, by name; pass
    /// the answer's `next_after` as `page["after"]` for the next page.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid page, a missing permission, or a
    /// failed request.
    #[pyo3(signature = (page=None))]
    fn applications(
        &self,
        py: Python<'_>,
        page: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let page: RumApplicationPage = match page {
            Some(page) => document("page", page)?,
            None => RumApplicationPage::default(),
        };
        let list = crate::trace::block_on(py, self.handle(py)?.applications(&page))?;
        to_python(py, &list)
    }

    /// Delete application `name`.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid or unknown name, a missing
    /// permission, or a failed request.
    fn delete_application(&self, py: Python<'_>, name: &str) -> WyrdPyResult<()> {
        let name: RumApplicationName = identifier("name", name)?;
        Ok(crate::trace::block_on(
            py,
            self.handle(py)?.delete_application(&name),
        )?)
    }

    /// Relay one browser `RumBatch` dict to application `name` and return
    /// its receipt; a retried batch or event is counted as a duplicate.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid batch, a release or environment the
    /// application does not allow, a caller outside the application's
    /// Service, a missing permission, or a failed request.
    fn ingest(
        &self,
        py: Python<'_>,
        name: &str,
        batch: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let batch: RumBatch = document("batch", batch)?;
        let receipt = crate::trace::block_on(py, self.handle(py)?.ingest(&name, &batch))?;
        to_python(py, &receipt)
    }

    /// Upload one private source map of application `name` under a
    /// `RumSourceArtifactIdentity` dict and return the stored artifact.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid identity or map, a debug id the map
    /// does not declare, a missing permission, or a failed request.
    fn upload_source(
        &self,
        py: Python<'_>,
        name: &str,
        identity: &Bound<'_, PyAny>,
        source_map: Vec<u8>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let identity: RumSourceArtifactIdentity = document("identity", identity)?;
        let stored = crate::trace::block_on(
            py,
            self.handle(py)?.upload_source(&name, &identity, source_map),
        )?;
        to_python(py, &stored)
    }

    /// List application `name`'s live source artifacts.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid or unknown name, a missing
    /// permission, or a failed request.
    fn sources(&self, py: Python<'_>, name: &str) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let list = crate::trace::block_on(py, self.handle(py)?.sources(&name))?;
        to_python(py, &list)
    }

    /// Delete source artifact `artifact_id` of application `name`.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid or unknown id, a missing permission,
    /// or a failed request.
    fn delete_source(&self, py: Python<'_>, name: &str, artifact_id: &str) -> WyrdPyResult<()> {
        let name: RumApplicationName = identifier("name", name)?;
        let artifact: RumSourceArtifactId = identifier("artifact_id", artifact_id)?;
        Ok(crate::trace::block_on(
            py,
            self.handle(py)?.delete_source(&name, artifact),
        )?)
    }

    /// List application `name`'s sessions inside a `RumRange` dict.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid range, a missing permission, or a
    /// failed request.
    fn sessions(
        &self,
        py: Python<'_>,
        name: &str,
        range: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let range: RumRange = document("range", range)?;
        let list = crate::trace::block_on(py, self.handle(py)?.sessions(&name, &range))?;
        to_python(py, &list)
    }

    /// Read one session's ordered timeline inside a `RumRange` dict.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid id or range, an unknown session, a
    /// missing permission, or a failed request.
    fn session(
        &self,
        py: Python<'_>,
        name: &str,
        session_id: &str,
        range: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let session = identifier("session_id", session_id)?;
        let range: RumRange = document("range", range)?;
        let timeline =
            crate::trace::block_on(py, self.handle(py)?.session(&name, session, &range))?;
        to_python(py, &timeline)
    }

    /// List application `name`'s error groups inside a `RumRange` dict.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid range, a missing permission, or a
    /// failed request.
    fn errors(
        &self,
        py: Python<'_>,
        name: &str,
        range: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let range: RumRange = document("range", range)?;
        let groups = crate::trace::block_on(py, self.handle(py)?.errors(&name, &range))?;
        to_python(py, &groups)
    }

    /// Read one error event with its mapping; original frames appear only
    /// for a caller who may read private source.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid id or range, an unknown event, a
    /// missing permission, or a failed request.
    fn error(
        &self,
        py: Python<'_>,
        name: &str,
        event_id: &str,
        range: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let event = identifier("event_id", event_id)?;
        let range: RumRange = document("range", range)?;
        let detail = crate::trace::block_on(py, self.handle(py)?.error(&name, event, &range))?;
        to_python(py, &detail)
    }

    /// Summarize application `name`'s view vitals and resources inside a
    /// `RumRange` dict.
    ///
    /// # Errors
    /// Raises `WyrdError` for an invalid range, a missing permission, or a
    /// failed request.
    fn performance(
        &self,
        py: Python<'_>,
        name: &str,
        range: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let name: RumApplicationName = identifier("name", name)?;
        let range: RumRange = document("range", range)?;
        let summary = crate::trace::block_on(py, self.handle(py)?.performance(&name, &range))?;
        to_python(py, &summary)
    }
}

/// Register the native `rum` submodule's classes.
///
/// # Errors
/// Returns a Python error when the class cannot be added to the module.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Rum>()
}
