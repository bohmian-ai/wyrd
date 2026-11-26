//! `PyO3` boundary for the shared tenant usage handle.
//!
//! The read decodes its query dict into the typed wire contract at the edge,
//! calls [`wyrd_client::Usage`] with the GIL released, and returns the
//! server's report as plain Python values. Authorization, summing, and audit
//! stay on the server.

use pyo3::prelude::*;
use pyo3::types::PyModule;
use wyrd_client::Usage as NativeUsage;
use wyrd_client::usage::UsageQuery;
use wyrd_utils::py::{WyrdPyResult, pyobject_to_json};

use crate::operators::{decode, to_python};

/// Python-facing tenant usage handle.
///
/// Every call blocks the calling thread with the GIL released and returns the
/// server's report as a dict.
#[pyclass(module = "wyrd._wyrd.usage", name = "Usage")]
pub struct Usage {
    /// The one native handle every call delegates to, connected on the first
    /// server operation (or by `connect`).
    inner: crate::client::LazyConnection<NativeUsage>,
}

impl Usage {
    /// Return the connected native handle, connecting it on first use.
    ///
    /// # Errors
    /// Returns the stable configuration, credential, or refused-exchange
    /// error of the shared Rust `connect`.
    fn handle(&self, py: Python<'_>) -> WyrdPyResult<&NativeUsage> {
        Ok(self.inner.get(py, |client| async move {
            match client {
                Some(client) => NativeUsage::connect_with(&client).await,
                None => NativeUsage::connect().await,
            }
        })?)
    }
}

#[pymethods]
impl Usage {
    /// Build a usage handle acting as `client`, performing no IO.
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

    /// Connect a usage handle acting as `client` now.
    ///
    /// # Arguments
    /// * `client` - The `WyrdClient` every call is sent as, or `None` for the
    ///   ambient chain.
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

    /// Read the caller tenant's usage over one `UsageQuery` dict.
    ///
    /// # Errors
    /// Raises `WyrdError` when the query does not match the contract or is
    /// over-long, the caller lacks `usage:read`, accounting is unavailable,
    /// or the request fails.
    fn read(&self, py: Python<'_>, query: &Bound<'_, PyAny>) -> WyrdPyResult<Py<PyAny>> {
        let query: UsageQuery = decode("query", pyobject_to_json(query)?)?;
        let report = crate::trace::block_on(py, self.handle(py)?.read(&query))?;
        to_python(py, &report)
    }
}

/// Register the native `usage` submodule's classes.
///
/// # Errors
/// Returns a Python error when the class cannot be added to the module.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Usage>()
}
