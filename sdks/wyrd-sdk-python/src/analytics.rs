//! `PyO3` boundary for the shared saved analytics handle.
//!
//! Each method decodes its Python arguments into the typed wire contract at
//! the edge, calls [`wyrd_client::analytics::Analytics`] with the GIL
//! released, and returns the server's response as plain Python values. No
//! authorization, versioning, or execution logic lives here.

use pyo3::prelude::*;
use pyo3::types::PyModule;
use serde_json::Value;
use wyrd_client::analytics::{
    Analytics as NativeAnalytics, AnalyticsAssetId, AssetPageQuery, CopyAnalyticsAssetRequest,
    CreateAnalyticsAssetRequest, ExecuteAnalyticsRequest, ExecuteDashboardDefinitionRequest,
    ExecuteDashboardRequest, GrantAssetAccessRequest, ListAnalyticsAssetsQuery,
    ListAssetAccessQuery, RoleBindingId, SetMaintainerRequest, UpdateAnalyticsAssetRequest,
};
use wyrd_utils::py::{WyrdPyResult, pyobject_to_json};

use crate::operators::{decode, to_python};

/// Decode one asset id argument.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming `id` when it is not a `UUIDv7`.
fn asset(id: &str) -> WyrdPyResult<AnalyticsAssetId> {
    decode("id", Value::from(id))
}

/// Python-facing saved analytics handle.
///
/// Every call blocks the calling thread with the GIL released.
#[pyclass(module = "wyrd._wyrd.analytics", name = "Analytics")]
pub struct Analytics {
    /// The one native handle every call delegates to, connected on the first
    /// server operation.
    inner: crate::client::LazyConnection<NativeAnalytics>,
}

impl Analytics {
    /// Return the connected native handle, connecting it on first use.
    ///
    /// # Errors
    /// Returns the stable configuration, credential, or refused-exchange
    /// error of the shared Rust `connect`.
    fn handle(&self, py: Python<'_>) -> WyrdPyResult<&NativeAnalytics> {
        Ok(self.inner.get(py, |client| async move {
            match client {
                Some(client) => NativeAnalytics::connect_with(&client).await,
                None => NativeAnalytics::connect().await,
            }
        })?)
    }
}

#[pymethods]
impl Analytics {
    /// Build a handle acting as `client`, or the ambient chain when omitted,
    /// performing no IO until the first call.
    #[new]
    #[pyo3(signature = (client=None))]
    fn __new__(client: Option<PyRef<'_, crate::client::PyWyrdClient>>) -> Self {
        Self {
            inner: crate::client::LazyConnection::new(client.as_deref()),
        }
    }

    /// List one page of the assets the caller may read, optionally narrowed
    /// to one kind, one Service family, or the family of one exact Service
    /// release; pass the page's `next_cursor` as `after` for the next page.
    ///
    /// `service_uid` also lets a reader authorized only for that release see
    /// the family's associated assets.
    ///
    /// # Errors
    /// Raises `WyrdError` with `WYRD_SPEC_400_VALIDATION` when a filter does
    /// not match the wire contract, `WYRD_REGISTRY_404_CARD_NOT_FOUND` when
    /// `service_uid` names no Service the caller may read or `after` is not a
    /// returned cursor, and the server's
    /// stable error when the request otherwise fails.
    #[pyo3(signature = (include_archived=false, *, kind=None, service_family=None, service_uid=None, after=None))]
    fn list(
        &self,
        py: Python<'_>,
        include_archived: bool,
        kind: Option<&str>,
        service_family: Option<&str>,
        service_uid: Option<&str>,
        after: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let query = ListAnalyticsAssetsQuery {
            kind: kind
                .map(|kind| decode("kind", Value::from(kind)))
                .transpose()?,
            service_family: service_family
                .map(|name| decode("service_family", Value::from(name)))
                .transpose()?,
            service_uid: service_uid
                .map(|uid| decode("service_uid", Value::from(uid)))
                .transpose()?,
            include_archived,
            after,
        };
        let value = crate::trace::block_on(py, self.handle(py)?.list(&query))?;
        to_python(py, &value)
    }

    /// Save one new query, chart or dashboard from a `CreateAnalyticsAssetRequest` dict.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn create(&self, py: Python<'_>, request: &Bound<'_, PyAny>) -> WyrdPyResult<Py<PyAny>> {
        let request: CreateAnalyticsAssetRequest = decode("request", pyobject_to_json(request)?)?;
        let value = crate::trace::block_on(py, self.handle(py)?.create(&request))?;
        to_python(py, &value)
    }

    /// Read one asset at its current revision.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn get(&self, py: Python<'_>, id: &str) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let value = crate::trace::block_on(py, self.handle(py)?.get(&id))?;
        to_python(py, &value)
    }

    /// Read one asset at one exact revision.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn revision(&self, py: Python<'_>, id: &str, revision: u32) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let value = crate::trace::block_on(py, self.handle(py)?.revision(&id, revision))?;
        to_python(py, &value)
    }

    /// List the page of one asset's revisions after `after`, the previous
    /// page's `next_cursor`, newest first.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    #[pyo3(signature = (id, *, after=None))]
    fn revisions(
        &self,
        py: Python<'_>,
        id: &str,
        after: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let query = AssetPageQuery { after };
        let value = crate::trace::block_on(py, self.handle(py)?.revisions(&id, &query))?;
        to_python(py, &value)
    }

    /// Save a new revision from an `UpdateAnalyticsAssetRequest` dict's `base_revision`.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn update(
        &self,
        py: Python<'_>,
        id: &str,
        request: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let request: UpdateAnalyticsAssetRequest = decode("request", pyobject_to_json(request)?)?;
        let value = crate::trace::block_on(py, self.handle(py)?.update(&id, &request))?;
        to_python(py, &value)
    }

    /// Copy one readable revision into a new asset the caller maintains.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn copy(
        &self,
        py: Python<'_>,
        id: &str,
        request: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let request: CopyAnalyticsAssetRequest = decode("request", pyobject_to_json(request)?)?;
        let value = crate::trace::block_on(py, self.handle(py)?.copy(&id, &request))?;
        to_python(py, &value)
    }

    /// Archive one asset; existing pins keep working.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn archive(&self, py: Python<'_>, id: &str) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let value = crate::trace::block_on(py, self.handle(py)?.archive(&id))?;
        to_python(py, &value)
    }

    /// List the page of readable references to one asset after `after`,
    /// the previous page's `next_cursor`, with the hidden count.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    #[pyo3(signature = (id, *, after=None))]
    fn references(
        &self,
        py: Python<'_>,
        id: &str,
        after: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let query = AssetPageQuery { after };
        let value = crate::trace::block_on(py, self.handle(py)?.references(&id, &query))?;
        to_python(py, &value)
    }

    /// Show who may use one asset's definition, with the page of grants
    /// after `after`, the previous page's `next_cursor`.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    #[pyo3(signature = (id, *, after=None))]
    fn access(&self, py: Python<'_>, id: &str, after: Option<String>) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let query = ListAssetAccessQuery { after };
        let value = crate::trace::block_on(py, self.handle(py)?.access(&id, &query))?;
        to_python(py, &value)
    }

    /// Grant access from a `GrantAssetAccessRequest` dict.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn grant(
        &self,
        py: Python<'_>,
        id: &str,
        request: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let request: GrantAssetAccessRequest = decode("request", pyobject_to_json(request)?)?;
        let value = crate::trace::block_on(py, self.handle(py)?.grant(&id, &request))?;
        to_python(py, &value)
    }

    /// Revoke one explicit grant.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn revoke(&self, py: Python<'_>, id: &str, binding_id: &str) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let binding: RoleBindingId = decode("binding_id", Value::from(binding_id))?;
        let value = crate::trace::block_on(py, self.handle(py)?.revoke(&id, &binding))?;
        to_python(py, &value)
    }

    /// Reassign who maintains one asset.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn set_maintainer(
        &self,
        py: Python<'_>,
        id: &str,
        request: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let request: SetMaintainerRequest = decode("request", pyobject_to_json(request)?)?;
        let value = crate::trace::block_on(py, self.handle(py)?.set_maintainer(&id, &request))?;
        to_python(py, &value)
    }

    /// Run one saved or draft query or chart as the caller; a data refusal is the outcome, not an error.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn execute(&self, py: Python<'_>, request: &Bound<'_, PyAny>) -> WyrdPyResult<Py<PyAny>> {
        let request: ExecuteAnalyticsRequest = decode("request", pyobject_to_json(request)?)?;
        let value = crate::trace::block_on(py, self.handle(py)?.execute(&request))?;
        to_python(py, &value)
    }

    /// Run one dashboard's visible panels as the caller, each with its own outcome.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the caller lacks the needed access, or the
    /// request fails.
    fn execute_dashboard(
        &self,
        py: Python<'_>,
        id: &str,
        request: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let id = asset(id)?;
        let request: ExecuteDashboardRequest = decode("request", pyobject_to_json(request)?)?;
        let value = crate::trace::block_on(py, self.handle(py)?.execute_dashboard(&id, &request))?;
        to_python(py, &value)
    }

    /// Run one unsaved dashboard definition's panels as the caller, each with
    /// its own outcome; nothing is stored.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when an argument does
    /// not match the wire contract, the definition is invalid, or the request
    /// fails.
    fn execute_dashboard_definition(
        &self,
        py: Python<'_>,
        request: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<Py<PyAny>> {
        let request: ExecuteDashboardDefinitionRequest =
            decode("request", pyobject_to_json(request)?)?;
        let value =
            crate::trace::block_on(py, self.handle(py)?.execute_dashboard_definition(&request))?;
        to_python(py, &value)
    }

    /// Read the caller's personal Home selection; never writes.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when the selected
    /// dashboard is missing or unreadable, or the request fails.
    fn home(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        let value = crate::trace::block_on(py, self.handle(py)?.home())?;
        to_python(py, &value)
    }

    /// Select one readable, unassociated, unarchived dashboard as Home.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when `dashboard_id`
    /// is not an asset id, the dashboard cannot be selected, or the request
    /// fails.
    fn select_home(&self, py: Python<'_>, dashboard_id: &str) -> WyrdPyResult<()> {
        let id = asset(dashboard_id)?;
        Ok(crate::trace::block_on(
            py,
            self.handle(py)?.select_home(&id),
        )?)
    }

    /// Clear the caller's Home selection; no dashboard is deleted.
    ///
    /// # Errors
    /// Raises `WyrdError` with the server's stable error when the request
    /// fails.
    fn reset_home(&self, py: Python<'_>) -> WyrdPyResult<()> {
        Ok(crate::trace::block_on(py, self.handle(py)?.reset_home())?)
    }
}

/// Register the native `analytics` submodule's classes.
///
/// # Errors
/// Returns a Python error when the class cannot be added to the module.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Analytics>()
}
