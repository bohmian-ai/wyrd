//! Thin napi projection of the Rust-owned saved analytics handle.
//!
//! Every operation delegates to `wyrd_client::analytics::Analytics`; this
//! module only decodes Node strings into wire types and projects the server's
//! views through [`NativeLifecycleResult`], so refusals keep their stable codes.

use std::future::Future;
use std::result::Result as StdResult;

use napi::Env;
use napi::bindgen_prelude::PromiseRaw;
use napi_derive::napi;
use serde::Serialize;
use wyrd_client::analytics::{
    Analytics, AnalyticsAssetId, AssetPageQuery, CopyAnalyticsAssetRequest,
    CreateAnalyticsAssetRequest, ExecuteAnalyticsRequest, ExecuteDashboardDefinitionRequest,
    ExecuteDashboardRequest, GrantAssetAccessRequest, ListAnalyticsAssetsQuery,
    ListAssetAccessQuery, RoleBindingId, SetMaintainerRequest, UpdateAnalyticsAssetRequest,
};
use wyrd_spec::error::WyrdError;

use crate::client::NativeWyrdClient;
use crate::operators::decode;
use crate::{NativeLifecycleResult, NativeWyrdError};

/// Decode one asset id string.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming `id` for a non-UUID.
fn asset(id: &str) -> StdResult<AnalyticsAssetId, WyrdError> {
    decode("id", &serde_json::Value::String(id.to_owned()).to_string())
}

/// Spawn one handle call and project its view or refusal.
///
/// # Errors
/// Returns a napi error only when the view cannot be serialized.
fn run<T, F>(env: &Env, call: F) -> napi::Result<PromiseRaw<'_, NativeLifecycleResult>>
where
    T: Serialize,
    F: Future<Output = StdResult<T, WyrdError>> + Send + 'static,
{
    crate::trace::spawn(
        env,
        async move { NativeLifecycleResult::outcome(call.await) },
    )
}

/// Saved query, chart and dashboard handle over the shared `wyrd_client` handle.
#[napi]
pub struct NativeAnalytics {
    /// Shared handle owning transport and authentication.
    analytics: Analytics,
}

/// Closed result of connecting one analytics handle: the handle or a catalog error.
#[napi(object, object_from_js = false)]
pub struct NativeAnalyticsConnection {
    /// Connected handle when the connection succeeded.
    pub handle: Option<NativeAnalytics>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

#[napi]
impl NativeWyrdClient {
    /// Connects one analytics handle that calls the server as this client.
    ///
    /// # Errors
    ///
    /// Never returns a napi error; failures are carried in the result.
    #[napi]
    pub fn analytics<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeAnalyticsConnection>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            Ok(match Analytics::connect_with(&client).await {
                Ok(analytics) => NativeAnalyticsConnection {
                    handle: Some(NativeAnalytics { analytics }),
                    error: None,
                },
                Err(error) => NativeAnalyticsConnection {
                    handle: None,
                    error: Some(NativeWyrdError::from_wyrd(&error)),
                },
            })
        })
    }
}

/// Every method below returns a napi error only when the view cannot be
/// serialized; a malformed argument or server refusal is returned in the result.
#[napi]
impl NativeAnalytics {
    /// Lists readable assets from a serialized `ListAnalyticsAssetsQuery`.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn list<'env>(
        &self,
        env: &'env Env,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            analytics
                .list(&decode::<ListAnalyticsAssetsQuery>("query", &query_json)?)
                .await
        })
    }

    /// Saves one new asset from a serialized `CreateAnalyticsAssetRequest`.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn create<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            analytics
                .create(&decode::<CreateAnalyticsAssetRequest>(
                    "request",
                    &request_json,
                )?)
                .await
        })
    }

    /// Reads one asset at its current revision.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn get<'env>(
        &self,
        env: &'env Env,
        id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move { analytics.get(&asset(&id)?).await })
    }

    /// Reads one asset at one exact revision.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn revision<'env>(
        &self,
        env: &'env Env,
        id: String,
        revision: u32,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            analytics.revision(&asset(&id)?, revision).await
        })
    }

    /// Lists the page of one asset's revisions a serialized
    /// `AssetPageQuery` names, newest first.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn revisions<'env>(
        &self,
        env: &'env Env,
        id: String,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            analytics
                .revisions(
                    &asset(&id)?,
                    &decode::<AssetPageQuery>("query", &query_json)?,
                )
                .await
        })
    }

    /// Saves a new revision from a serialized `UpdateAnalyticsAssetRequest`.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn update<'env>(
        &self,
        env: &'env Env,
        id: String,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            let request = decode::<UpdateAnalyticsAssetRequest>("request", &request_json)?;
            analytics.update(&asset(&id)?, &request).await
        })
    }

    /// Copies one readable revision from a serialized `CopyAnalyticsAssetRequest`.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn copy<'env>(
        &self,
        env: &'env Env,
        id: String,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            let request = decode::<CopyAnalyticsAssetRequest>("request", &request_json)?;
            analytics.copy(&asset(&id)?, &request).await
        })
    }

    /// Archives one asset.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn archive<'env>(
        &self,
        env: &'env Env,
        id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move { analytics.archive(&asset(&id)?).await })
    }

    /// Lists the page of readable references to one asset a serialized
    /// `AssetPageQuery` names, with the hidden count.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn references<'env>(
        &self,
        env: &'env Env,
        id: String,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            analytics
                .references(
                    &asset(&id)?,
                    &decode::<AssetPageQuery>("query", &query_json)?,
                )
                .await
        })
    }

    /// Shows one asset's maintainer, association and the page of explicit
    /// grants a serialized `ListAssetAccessQuery` names.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn access<'env>(
        &self,
        env: &'env Env,
        id: String,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            analytics
                .access(
                    &asset(&id)?,
                    &decode::<ListAssetAccessQuery>("query", &query_json)?,
                )
                .await
        })
    }

    /// Grants access from a serialized `GrantAssetAccessRequest`.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn grant<'env>(
        &self,
        env: &'env Env,
        id: String,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            let request = decode::<GrantAssetAccessRequest>("request", &request_json)?;
            analytics.grant(&asset(&id)?, &request).await
        })
    }

    /// Revokes one explicit grant.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn revoke<'env>(
        &self,
        env: &'env Env,
        id: String,
        binding_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            let binding = decode::<RoleBindingId>(
                "binding_id",
                &serde_json::Value::String(binding_id).to_string(),
            )?;
            analytics.revoke(&asset(&id)?, &binding).await
        })
    }

    /// Reassigns the maintainer from a serialized `SetMaintainerRequest`.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn set_maintainer<'env>(
        &self,
        env: &'env Env,
        id: String,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            let request = decode::<SetMaintainerRequest>("request", &request_json)?;
            analytics.set_maintainer(&asset(&id)?, &request).await
        })
    }

    /// Runs one query or chart from a serialized `ExecuteAnalyticsRequest`.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn execute<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            analytics
                .execute(&decode::<ExecuteAnalyticsRequest>(
                    "request",
                    &request_json,
                )?)
                .await
        })
    }

    /// Runs one dashboard from a serialized `ExecuteDashboardRequest`.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn execute_dashboard<'env>(
        &self,
        env: &'env Env,
        id: String,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            let request = decode::<ExecuteDashboardRequest>("request", &request_json)?;
            analytics.execute_dashboard(&asset(&id)?, &request).await
        })
    }

    /// Runs one unsaved dashboard definition from a serialized
    /// `ExecuteDashboardDefinitionRequest`; nothing is stored.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn execute_dashboard_definition<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            let request = decode::<ExecuteDashboardDefinitionRequest>("request", &request_json)?;
            analytics.execute_dashboard_definition(&request).await
        })
    }

    /// Reads the caller's personal Home selection; never writes.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn home<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move { analytics.home().await })
    }

    /// Selects one readable, unassociated, unarchived dashboard as Home.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn select_home<'env>(
        &self,
        env: &'env Env,
        dashboard_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move {
            analytics.select_home(&asset(&dashboard_id)?).await
        })
    }

    /// Clears the caller's Home selection; no dashboard is deleted.
    ///
    /// # Errors
    /// See the impl note.
    #[napi]
    pub fn reset_home<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let analytics = self.analytics.clone();
        run(env, async move { analytics.reset_home().await })
    }
}
