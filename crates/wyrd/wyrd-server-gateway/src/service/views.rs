//! Bounded administration views and section mutations.
//!
//! Each view authorizes `gateway:read` once, reads its stored configuration
//! in a fixed number of flat, bounded statements on one tenant transaction,
//! and attaches facts this replica holds in memory.
//! None loads the runtime snapshot, so no view prepares an inference
//! credential; the pinned enforcement catalog is the only other read, and
//! only when this replica does not hold it. Section mutations lock the
//! policy row once and write only the section or model they name.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use chrono::{DateTime, Utc};
use serde_json::Value;
use wyrd_gateway::{PreparedDeployment, PriceBook, PriceCatalog};
use wyrd_runtime::Permission;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{
    CurrencyCode, GATEWAY_PRICE_HISTORY_PAGE, GATEWAY_VIEW_MAX_PAGE, GatewayContractError,
    GatewayControlsView, GatewayDeploymentModels, GatewayDeploymentState, GatewayDeploymentsView,
    GatewayFallbackPolicy, GatewayGovernancePatch, GatewayGovernancePolicy, GatewayModelPricing,
    GatewayModelPricingSummary, GatewayOverviewView, GatewayPriceHistory, GatewayPriceRetired,
    GatewayPriceRetirement, GatewayPriceSource, GatewayPriceVersionWrite, GatewayPricingView,
    GatewayViewQuery, ModelRef, ProviderCredentialInventory, ProviderCredentialState,
    ProviderCredentialUse, ProviderDeployment,
};
use wyrd_spec::ids::{ProviderCredentialName, ProviderDeploymentName};
use wyrd_sql::queries::gateway::{
    GatewayPriceProbe, GatewayPricingWrite, gateway_active_currency, gateway_credential_inventory,
    gateway_deployment_models, gateway_deployment_names, gateway_deployment_states,
    gateway_model_keys, gateway_model_prices, gateway_policies, gateway_price_history,
    insert_gateway_pricing, lock_gateway_governance, retire_gateway_pricing,
    update_gateway_policies,
};
use wyrd_sql::queries::tenant_policies::advance;
use wyrd_sql::row_types::gateway::{
    GatewayModelPriceRow, GatewayPolicyRow, GatewayPriceVersionRow,
};

use super::super::ledger::GatewayLedger;
use super::{
    GatewayAdministration, capture_from, credential_view, decode, decode_or_default, encode,
    internal, invalid, price_content, price_in_force, unavailable,
};
use wyrd_server_auth::Caller;

/// Currency a workspace with no active price or budget quotes in: the
/// catalog's.
const DEFAULT_CURRENCY: &str = "USD";

/// One validated page request.
struct Page {
    /// Cursor of the previous page.
    after: Option<String>,
    /// Rows wanted.
    limit: u32,
}

impl Page {
    /// Validates `query`'s paging.
    ///
    /// # Errors
    /// Returns `GatewayInvalidConfiguration` for field `limit` outside 1–200
    /// or an over-long cursor.
    fn of(query: &GatewayViewQuery) -> Result<Self, WyrdError> {
        let limit = query.limit.unwrap_or(GATEWAY_VIEW_MAX_PAGE);
        if !(1..=GATEWAY_VIEW_MAX_PAGE).contains(&limit) {
            return Err(invalid(GatewayContractError::new(
                "limit",
                "must be between 1 and 200",
            )));
        }
        if query.after.as_ref().is_some_and(|after| after.len() > 512) {
            return Err(invalid(GatewayContractError::new("after", "is too long")));
        }
        Ok(Self {
            after: query.after.clone(),
            limit,
        })
    }

    /// The SQL limit: one row past the page says whether another exists.
    fn probe(&self) -> i64 {
        i64::from(self.limit) + 1
    }

    /// Truncates `rows` to the page and returns the next cursor `key` gives.
    fn cut<T>(&self, rows: &mut Vec<T>, key: impl Fn(&T) -> String) -> Option<String> {
        let size = self.limit as usize;
        if rows.len() <= size {
            return None;
        }
        rows.truncate(size);
        rows.last().map(key)
    }
}

/// One model of the Pricing view's price batch, decoded.
struct StoredModel {
    /// The model's address.
    model: ModelRef,
    /// The deployment document, if it exists.
    stored: Option<ProviderDeployment>,
    /// Active tenant version in force now.
    in_force: Option<GatewayModelPricing>,
    /// Whether any tenant version is active.
    overridden: bool,
}

impl TryFrom<GatewayModelPriceRow> for StoredModel {
    type Error = WyrdError;

    /// Decodes one priced or listed model.
    ///
    /// # Errors
    /// Returns `Internal` when a stored name or document no longer decodes.
    fn try_from(row: GatewayModelPriceRow) -> Result<Self, WyrdError> {
        Ok(Self {
            model: model_ref(row.deployment, row.model)?,
            stored: row.stored.map(decode::<ProviderDeployment>).transpose()?,
            in_force: row
                .in_force
                .map(decode::<GatewayModelPricing>)
                .transpose()?,
            overridden: row.overridden,
        })
    }
}

impl StoredModel {
    /// `model`'s prices in force at `now` under the `analytics` and
    /// `enforcement` books, with what `priced` stores of it. A model absent
    /// from `priced` has no adapter and no override.
    fn summary(
        priced: &[Self],
        model: ModelRef,
        analytics: &PriceBook<'_>,
        enforcement: &PriceBook<'_>,
        now: DateTime<Utc>,
    ) -> GatewayModelPricingSummary {
        let stored = priced.iter().find(|m| m.model == model);
        let in_force = stored.and_then(|m| m.in_force.as_ref());
        let analytics = price_in_force(analytics, &model, now);
        let since = analytics
            .as_ref()
            .filter(|price| price.source == GatewayPriceSource::Tenant)
            .and(in_force)
            .map(|entry| entry.effective_at);
        GatewayModelPricingSummary {
            analytics,
            enforcement: price_in_force(enforcement, &model, now),
            since,
            adapter: stored
                .and_then(|m| m.stored.as_ref())
                .map(|d| d.adapter.clone()),
            overridden: stored.is_some_and(|m| m.overridden),
            model,
        }
    }
}

/// One history page of the model `summary` describes from `rows`, read newest
/// first with one row past the page to tell whether another follows.
///
/// # Errors
/// Returns `Internal` when a stored version no longer decodes.
fn history_page(
    summary: GatewayModelPricingSummary,
    rows: Vec<GatewayPriceVersionRow>,
) -> Result<GatewayPriceHistory, WyrdError> {
    let mut versions = rows
        .into_iter()
        .map(|row| decode::<GatewayModelPricing>(row.entry))
        .collect::<Result<Vec<_>, _>>()?;
    let size = GATEWAY_PRICE_HISTORY_PAGE as usize;
    let next_before = (versions.len() > size).then(|| {
        versions.truncate(size);
        versions.last().map(|v| v.effective_at)
    });
    Ok(GatewayPriceHistory {
        summary,
        versions,
        next_before: next_before.flatten(),
    })
}

/// The model address a query parameter holds, if it was given.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for a malformed address.
fn address(value: Option<&str>) -> Result<Option<ModelRef>, WyrdError> {
    value
        .map(ModelRef::from_projection)
        .transpose()
        .map_err(invalid)
}

/// A stored `(deployment, model)` key as a model address.
///
/// # Errors
/// Returns `Internal` when a stored name is not a valid identifier.
fn model_ref(deployment: String, model: String) -> Result<ModelRef, WyrdError> {
    Ok(ModelRef {
        deployment: ProviderDeploymentName::new(deployment).map_err(internal)?,
        model: wyrd_spec::ids::ModelId::new(model).map_err(internal)?,
    })
}

impl GatewayAdministration<'_> {
    /// The Overview's deployment names and this replica's recording health.
    ///
    /// One statement; recording counts are read from memory.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:read`,
    /// `GatewayInvalidConfiguration` for invalid paging, and storage errors.
    pub async fn overview_view(
        &self,
        caller: &Caller,
        query: &GatewayViewQuery,
    ) -> Result<GatewayOverviewView, WyrdError> {
        let page = Page::of(query)?;
        let mut names = self
            .audited(
                caller,
                &Permission::gateway_read(),
                "gateway.view.overview",
                "gateway_provider_deployments",
                |mut conn| async move {
                    let names =
                        gateway_deployment_names(&mut conn, page.after.as_deref(), page.probe())
                            .await
                            .map_err(unavailable)?;
                    conn.commit().await.map_err(unavailable)?;
                    Ok(names)
                },
            )
            .await?;
        let page = Page::of(query)?;
        let next = page.cut(&mut names, Clone::clone);
        Ok(GatewayOverviewView {
            deployments: names
                .into_iter()
                .map(|name| ProviderDeploymentName::new(name).map_err(internal))
                .collect::<Result<_, _>>()?,
            next,
            recording: self.state.gateway.recorder().health(caller.data_tenant_id),
        })
    }

    /// One page of deployments with their credential state and this
    /// replica's cooldown, plus the fallback policy.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:read`,
    /// `GatewayInvalidConfiguration` for invalid paging, and storage errors.
    pub async fn deployments_view(
        &self,
        caller: &Caller,
        query: &GatewayViewQuery,
    ) -> Result<GatewayDeploymentsView, WyrdError> {
        let page = Page::of(query)?;
        let (after, probe) = (page.after.clone(), page.probe());
        let (mut rows, policies) = self
            .audited(
                caller,
                &Permission::gateway_read(),
                "gateway.view.deployments",
                "gateway_provider_deployments",
                |mut conn| async move {
                    let rows = gateway_deployment_states(&mut conn, after.as_deref(), probe)
                        .await
                        .map_err(unavailable)?;
                    let policies = gateway_policies(&mut conn).await.map_err(unavailable)?;
                    conn.commit().await.map_err(unavailable)?;
                    Ok((rows, policies))
                },
            )
            .await?;
        let next = page.cut(&mut rows, |row| row.name.clone());
        let health = self.state.gateway.engine().health();
        let tenant = caller.data_tenant_id;
        Ok(GatewayDeploymentsView {
            deployments: rows
                .into_iter()
                .map(|row| {
                    let deployment: ProviderDeployment = decode(row.deployment)?;
                    Ok(GatewayDeploymentState {
                        cooling_down: !health.is_healthy(tenant, &deployment.name),
                        deployment,
                        credential_state: row
                            .credential_state
                            .map(|state| decode::<ProviderCredentialState>(Value::String(state)))
                            .transpose()?,
                    })
                })
                .collect::<Result<_, WyrdError>>()?,
            next,
            fallback: decode_or_default(policies.fallback)?,
        })
    }

    /// Governance without pricing, fallback, capture, quota state and one
    /// page of deployment models.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:read`,
    /// `GatewayInvalidConfiguration` for invalid paging, and storage or
    /// `Internal` errors.
    pub async fn controls_view(
        &self,
        caller: &Caller,
        query: &GatewayViewQuery,
    ) -> Result<GatewayControlsView, WyrdError> {
        let page = Page::of(query)?;
        let (after, probe) = (page.after.clone(), page.probe());
        let (policies, currency, mut rows) = self
            .audited(
                caller,
                &Permission::gateway_read(),
                "gateway.view.controls",
                "gateway_governance_policy",
                |mut conn| async move {
                    let policies = gateway_policies(&mut conn).await.map_err(unavailable)?;
                    let currency = gateway_active_currency(&mut conn)
                        .await
                        .map_err(unavailable)?;
                    let rows = gateway_deployment_models(&mut conn, after.as_deref(), probe)
                        .await
                        .map_err(unavailable)?;
                    conn.commit().await.map_err(unavailable)?;
                    Ok((policies, currency, rows))
                },
            )
            .await?;
        let governance: GatewayGovernancePolicy = decode_or_default(policies.governance)?;
        let next = page.cut(&mut rows, |row| row.name.clone());
        let deployments = rows
            .into_iter()
            .map(|row| {
                Ok(GatewayDeploymentModels {
                    name: ProviderDeploymentName::new(row.name).map_err(internal)?,
                    models: decode(row.models.unwrap_or(Value::Null))?,
                })
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let quotas = GatewayLedger::new(self.state.gateway.usage()).quotas(
            caller.data_tenant_id,
            &governance,
            Utc::now(),
        )?;
        let currency = workspace_currency(currency.as_deref(), &governance)?;
        Ok(GatewayControlsView {
            limits: governance.limits,
            budgets: governance.budgets,
            unknown_cost: governance.unknown_cost,
            currency,
            fallback: decode_or_default::<GatewayFallbackPolicy>(policies.fallback)?,
            capture: capture_from(policies.capture)?,
            quotas,
            deployments,
            next,
        })
    }

    /// One page of priced or listed models with the analytics and
    /// enforcement price in force, and the requested model's history page.
    ///
    /// # Cancellation
    /// Changes no configuration or price. The audited decision precedes the
    /// first await and survives a dropped call; the tenant transaction only
    /// reads, and is rolled back when dropped. At most a pinned price catalog
    /// stays cached in memory.
    ///
    /// # Retry
    /// Safe to repeat with the same query. Each call audits its own decision
    /// and prices at its own instant, so pages read across a price change may
    /// differ.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:read`,
    /// `GatewayInvalidConfiguration` for invalid paging or a malformed
    /// model address, and storage or `Internal` errors.
    pub async fn pricing_view(
        &self,
        caller: &Caller,
        query: &GatewayViewQuery,
    ) -> Result<GatewayPricingView, WyrdError> {
        let page = Page::of(query)?;
        let after = address(page.after.as_deref())?;
        let history = address(query.model.as_deref())?;
        let now = Utc::now();
        let (after_ref, history_ref, before, probe, size) = (
            after.as_ref(),
            history.as_ref(),
            query.before,
            page.probe(),
            page.limit as usize,
        );
        let (policies, currency, mut keys, prices, versions) = self
            .audited(
                caller,
                &Permission::gateway_read(),
                "gateway.view.pricing",
                "gateway_governance_policy",
                |mut conn| async move {
                    let policies = gateway_policies(&mut conn).await.map_err(unavailable)?;
                    let currency = gateway_active_currency(&mut conn)
                        .await
                        .map_err(unavailable)?;
                    let keys = gateway_model_keys(
                        &mut conn,
                        after_ref.map(|m| (m.deployment.as_str(), m.model.as_str())),
                        probe,
                    )
                    .await
                    .map_err(unavailable)?;
                    // The shown page and the opened model, which may lie off
                    // it; the probe row is never priced.
                    let mut wanted: Vec<(&str, &str)> = keys
                        .iter()
                        .take(size)
                        .map(|key| (key.deployment.as_str(), key.model.as_str()))
                        .collect();
                    if let Some(model) = history_ref {
                        let pair = (model.deployment.as_str(), model.model.as_str());
                        if !wanted.contains(&pair) {
                            wanted.push(pair);
                        }
                    }
                    let prices = if wanted.is_empty() {
                        Vec::new()
                    } else {
                        gateway_model_prices(&mut conn, &wanted, now)
                            .await
                            .map_err(unavailable)?
                    };
                    let versions = match history_ref {
                        Some(model) => Some(
                            gateway_price_history(
                                &mut conn,
                                (model.deployment.as_str(), model.model.as_str()),
                                before,
                                i64::from(GATEWAY_PRICE_HISTORY_PAGE) + 1,
                            )
                            .await
                            .map_err(unavailable)?,
                        ),
                        None => None,
                    };
                    conn.commit().await.map_err(unavailable)?;
                    Ok((policies, currency, keys, prices, versions))
                },
            )
            .await?;
        let mut governance: GatewayGovernancePolicy = decode_or_default(policies.governance)?;
        let currency = workspace_currency(currency.as_deref(), &governance)?;
        let next = page.cut(&mut keys, |key| format!("{}/{}", key.deployment, key.model));
        let priced = prices
            .into_iter()
            .map(StoredModel::try_from)
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let enforcement_catalog = self.enforcement_catalog(caller, &governance).await?;
        let analytics_catalog = self.state.gateway.catalogs().active();
        // The book needs only each priced model's version in force and
        // deployment adapter; retained history never enters it.
        governance.pricing = priced.iter().filter_map(|m| m.in_force.clone()).collect();
        let deployments: Vec<PreparedDeployment> = priced
            .iter()
            .filter_map(|m| m.stored.clone().map(Into::into))
            .collect();
        let analytics = PriceBook::new(&governance, &deployments, analytics_catalog.as_deref());
        let enforcement = PriceBook::new(&governance, &deployments, enforcement_catalog.as_deref());
        let summary = |model| StoredModel::summary(&priced, model, &analytics, &enforcement, now);
        let models = keys
            .into_iter()
            .map(|key| Ok(summary(model_ref(key.deployment, key.model)?)))
            .collect::<Result<_, WyrdError>>()?;
        let history = history
            .zip(versions)
            .map(|(model, rows)| history_page(summary(model), rows))
            .transpose()?;
        Ok(GatewayPricingView {
            catalog: self.state.gateway.catalogs().status(),
            enforcement_catalog_revision: governance.catalog_revision.clone(),
            currency,
            models,
            next,
            history,
        })
    }

    /// One page of redacted credentials with the deployments naming each,
    /// or only the credential `query.name` names.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:read`,
    /// `GatewayInvalidConfiguration` for invalid paging, and storage or
    /// `Internal` errors.
    pub async fn credential_inventory(
        &self,
        caller: &Caller,
        query: &GatewayViewQuery,
    ) -> Result<ProviderCredentialInventory, WyrdError> {
        let page = Page::of(query)?;
        let (after, probe) = (page.after.clone(), page.probe());
        let name = query.name.clone();
        let mut rows = self
            .audited(
                caller,
                &Permission::gateway_read(),
                "gateway.provider_credential.list",
                "gateway_provider_credentials",
                |mut conn| async move {
                    let name = name.as_ref().map(ProviderCredentialName::as_str);
                    let rows =
                        gateway_credential_inventory(&mut conn, after.as_deref(), probe, name)
                            .await
                            .map_err(unavailable)?;
                    conn.commit().await.map_err(unavailable)?;
                    Ok(rows)
                },
            )
            .await?;
        let next = page.cut(&mut rows, |row| row.credential.name.clone());
        Ok(ProviderCredentialInventory {
            credentials: rows
                .into_iter()
                .map(|row| {
                    Ok(ProviderCredentialUse {
                        credential: credential_view(row.credential)?,
                        deployments: row
                            .deployments
                            .into_iter()
                            .map(|name| ProviderDeploymentName::new(name).map_err(internal))
                            .collect::<Result<_, _>>()?,
                    })
                })
                .collect::<Result<_, WyrdError>>()?,
            next,
        })
    }

    /// Replaces only the governance sections `patch` names; pricing and
    /// omitted sections stay as stored, and the enforcement catalog is
    /// pinned as a full replacement pins it.
    ///
    /// Three Gateway statements: ensure, lock with the active currency,
    /// update; then the policy revision advances.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:write`,
    /// `GatewayInvalidConfiguration` for an invalid section or a budget
    /// currency differing from active pricing, and storage errors.
    pub async fn patch_governance(
        &self,
        caller: &Caller,
        patch: GatewayGovernancePatch,
    ) -> Result<GatewayGovernancePolicy, WyrdError> {
        self.audited(
            caller,
            &Permission::gateway_write(),
            "gateway.governance_policy.patch",
            "gateway_governance_policy",
            |mut conn| async move {
                let locked = lock_gateway_governance(&mut conn, None)
                    .await
                    .map_err(unavailable)?;
                let mut governance: GatewayGovernancePolicy =
                    decode_or_default(locked.policies.governance.clone())?;
                if let Some(limits) = patch.limits {
                    governance.limits = limits;
                }
                if let Some(budgets) = patch.budgets {
                    governance.budgets = budgets;
                }
                if let Some(unknown) = patch.unknown_cost {
                    governance.unknown_cost = unknown;
                }
                governance.validate().map_err(invalid)?;
                if let (Some(active), Some(budget)) =
                    (locked.currency.as_deref(), governance.budgets.first())
                    && budget.currency.as_str() != active
                {
                    return Err(invalid(GatewayContractError::new(
                        "budgets[0].currency",
                        "budgets and active pricing must use one currency",
                    )));
                }
                self.store_governance(&mut conn, locked.policies, &mut governance)
                    .await?;
                conn.commit().await.map_err(unavailable)?;
                Ok(governance)
            },
        )
        .await
    }

    /// Adds an active tenant pricing version for one model, labelled
    /// `tenant-<date>` with the first free `-<n>` suffix; earlier versions
    /// are kept.
    ///
    /// Four Gateway statements: ensure, lock with the model's facts, insert,
    /// update; then the policy revision advances.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:write`,
    /// `GatewayInvalidConfiguration` for invalid rates, a currency differing
    /// from active pricing or budgets, or a version already effective at the
    /// same time, and storage errors.
    pub async fn add_price(
        &self,
        caller: &Caller,
        write: GatewayPriceVersionWrite,
    ) -> Result<GatewayModelPricing, WyrdError> {
        let base = format!("tenant-{}", write.effective_at.format("%Y-%m-%d"));
        self.audited(
            caller,
            &Permission::gateway_write(),
            "gateway.model_price.add",
            "gateway_governance_policy",
            |mut conn| async move {
                let locked = lock_gateway_governance(
                    &mut conn,
                    Some(GatewayPriceProbe {
                        deployment: write.model.deployment.as_str(),
                        model: write.model.model.as_str(),
                        base: &base,
                        effective_at: write.effective_at,
                    }),
                )
                .await
                .map_err(unavailable)?;
                if locked.clash {
                    return Err(invalid(GatewayContractError::new(
                        "effective_at",
                        "duplicate model and effective_at",
                    )));
                }
                if locked
                    .currency
                    .as_deref()
                    .is_some_and(|active| active != write.currency.as_str())
                {
                    return Err(invalid(GatewayContractError::new(
                        "currency",
                        "budgets and active pricing must use one currency",
                    )));
                }
                // One more label than are taken always leaves one free.
                let version = (1..=locked.taken.len() + 1)
                    .map(|n| {
                        if n == 1 {
                            base.clone()
                        } else {
                            format!("{base}-{n}")
                        }
                    })
                    .find(|label| !locked.taken.contains(label))
                    .ok_or_else(|| internal("no free pricing version label"))?;
                let entry = GatewayModelPricing {
                    model: write.model,
                    version,
                    currency: write.currency,
                    effective_at: write.effective_at,
                    active: true,
                    rates: write.rates,
                };
                let mut governance: GatewayGovernancePolicy =
                    decode_or_default(locked.policies.governance.clone())?;
                // Validates the new version with the stored budgets' currency.
                GatewayGovernancePolicy {
                    pricing: vec![entry.clone()],
                    ..governance.clone()
                }
                .validate()
                .map_err(|error| {
                    invalid(GatewayContractError::new(
                        error.field.replacen("pricing[0]", "price", 1),
                        error.reason,
                    ))
                })?;
                let document = price_content(&entry)?;
                insert_gateway_pricing(
                    &mut conn,
                    GatewayPricingWrite {
                        deployment: entry.model.deployment.as_str(),
                        model: entry.model.model.as_str(),
                        version: &entry.version,
                        effective_at: entry.effective_at,
                        active: true,
                        entry: &document,
                    },
                )
                .await
                .map_err(unavailable)?;
                self.store_governance(&mut conn, locked.policies, &mut governance)
                    .await?;
                conn.commit().await.map_err(unavailable)?;
                Ok(entry)
            },
        )
        .await
    }

    /// Stops every active tenant pricing version of one model; versions are
    /// retained so recorded calls keep their provenance.
    ///
    /// Four Gateway statements: ensure, lock, retire, update; then the
    /// policy revision advances.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:write` and storage errors.
    pub async fn retire_price(
        &self,
        caller: &Caller,
        retirement: GatewayPriceRetirement,
    ) -> Result<GatewayPriceRetired, WyrdError> {
        self.audited(
            caller,
            &Permission::gateway_write(),
            "gateway.model_price.retire",
            "gateway_governance_policy",
            |mut conn| async move {
                let locked = lock_gateway_governance(&mut conn, None)
                    .await
                    .map_err(unavailable)?;
                let retired = retire_gateway_pricing(
                    &mut conn,
                    retirement.model.deployment.as_str(),
                    retirement.model.model.as_str(),
                )
                .await
                .map_err(unavailable)?;
                let mut governance: GatewayGovernancePolicy =
                    decode_or_default(locked.policies.governance.clone())?;
                self.store_governance(&mut conn, locked.policies, &mut governance)
                    .await?;
                conn.commit().await.map_err(unavailable)?;
                Ok(GatewayPriceRetired { retired })
            },
        )
        .await
    }

    /// Pins the enforcement catalog for `governance` and writes it, without
    /// pricing, on the locked policy row, and advances the tenant policy
    /// revision in the same transaction: governance and pricing are sections
    /// of the tenant policy, so every write to either names a new revision.
    ///
    /// # Errors
    /// Returns `Internal` when encoding fails and storage errors.
    async fn store_governance(
        &self,
        conn: &mut wyrd_sql::TenantConn<'_>,
        mut policies: GatewayPolicyRow,
        governance: &mut GatewayGovernancePolicy,
    ) -> Result<(), WyrdError> {
        governance.catalog_revision = self.pinned_revision(governance);
        governance.pricing.clear();
        policies.governance = Some(encode(&*governance)?);
        update_gateway_policies(conn, &policies)
            .await
            .map_err(unavailable)?;
        let tenant = conn.data_tenant_id();
        advance(conn, tenant).await.map_err(unavailable)?;
        Ok(())
    }

    /// The catalog revision enforcement values `governance` against: this
    /// replica's snapshot's when it holds the same pin, else the pinned
    /// revision from the catalog owner.
    ///
    /// # Errors
    /// Returns the catalog owner's storage errors.
    async fn enforcement_catalog(
        &self,
        caller: &Caller,
        governance: &GatewayGovernancePolicy,
    ) -> Result<Option<std::sync::Arc<PriceCatalog>>, WyrdError> {
        let Some(revision) = governance.catalog_revision.as_deref() else {
            return Ok(None);
        };
        if let Some(snapshot) = self.state.gateway.snapshots().cached(caller.data_tenant_id)
            && snapshot.governance.catalog_revision.as_deref() == Some(revision)
        {
            return Ok(snapshot.enforcement_prices.clone());
        }
        self.state
            .gateway
            .catalogs()
            .pinned(self.postgres.wyrd(), revision)
            .await
    }
}

/// The one currency active prices and budgets share, else `USD`.
///
/// # Errors
/// Returns `Internal` when a stored currency is not a currency code.
fn workspace_currency(
    active: Option<&str>,
    governance: &GatewayGovernancePolicy,
) -> Result<CurrencyCode, WyrdError> {
    let code = active
        .or_else(|| governance.budgets.first().map(|b| b.currency.as_str()))
        .unwrap_or(DEFAULT_CURRENCY);
    CurrencyCode::new(code).map_err(internal)
}
