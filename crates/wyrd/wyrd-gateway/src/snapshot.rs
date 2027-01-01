//! Immutable tenant configuration admitted for one gateway call.
//!
//! `wyrd-server` reads these values from tenant Postgres at admission and the
//! gateway executes against them unchanged, so a concurrent administrative
//! replacement affects only newly admitted calls.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::collections::BTreeSet;
use std::ops::Deref;
use std::sync::Arc;

use secrecy::SecretString;
use serde::Deserialize;
use tokio::sync::watch;
use url::Url;
use wyrd_spec::DataTenantId;
use wyrd_spec::gateway::{
    ExternalSecretReference, GatewayCapturePolicy, GatewayFallbackPolicy, GatewayGovernancePolicy,
    ModelRef, ProviderCredentialState, ProviderDeployment,
};
use wyrd_spec::ids::{
    CredentialBindingName, ProviderCredentialName, ProviderDeploymentName, ProviderId,
    SecretBackendName,
};
use wyrd_spec::security::SecretRef;

use crate::providers::Provider;
use crate::{CredentialError, PriceCatalog};

/// Complete gateway configuration of one tenant at call admission.
#[derive(Debug, Clone)]
pub struct GatewayTenantSnapshot {
    /// Deployments ordered by name, prepared once for every call the snapshot
    /// admits.
    pub deployments: Vec<PreparedDeployment>,
    /// Credential resolution inputs ordered by name.
    pub credentials: Vec<GatewayCredentialSnapshot>,
    /// Fallback policy.
    pub fallback: GatewayFallbackPolicy,
    /// Governance policy including retained pricing.
    pub governance: GatewayGovernancePolicy,
    /// Capture policy with its version.
    pub capture: GatewayCapturePolicy,
    /// The price catalog revision `governance.catalog_revision` pins for
    /// budget and unknown-cost enforcement, loaded with the snapshot so
    /// admission never reads storage; `None` when nothing is pinned or the
    /// pinned revision is unavailable, which leaves catalog-only models
    /// unpriced for enforcement.
    pub enforcement_prices: Option<Arc<PriceCatalog>>,
}

impl GatewayTenantSnapshot {
    /// Finds the deployment named `name`, if the tenant has one.
    #[must_use]
    pub fn deployment(&self, name: &ProviderDeploymentName) -> Option<&PreparedDeployment> {
        self.deployments
            .iter()
            .find(|deployment| &deployment.name == name)
    }

    /// Every exact model the tenant's enabled deployments list, ordered by
    /// deployment then model; an open deployment lists none, and neither does
    /// one whose built-in provider this release only reads.
    ///
    /// This is the tenant's whole inventory: callers authorize each model
    /// before showing it.
    #[must_use]
    pub fn inventory(&self) -> BTreeSet<ModelRef> {
        self.deployments
            .iter()
            .filter(|deployment| deployment.adapter.enabled())
            .flat_map(|deployment| {
                deployment.models.iter().flatten().map(|model| ModelRef {
                    deployment: deployment.name.clone(),
                    model: model.clone(),
                })
            })
            .collect()
    }

    /// Finds the credential named `name`, if the tenant has one.
    #[must_use]
    pub fn credential(&self, name: &ProviderCredentialName) -> Option<&GatewayCredentialSnapshot> {
        self.credentials
            .iter()
            .find(|credential| &credential.name == name)
    }
}

/// One deployment bound to its supplier, with the endpoint configuration every
/// attempt on it reuses.
///
/// Decoding a tenant snapshot prepares each deployment once: its supplier is
/// selected, a compatible base URL parsed, and a custom key header name
/// checked there, not per attempt. Clones share that one preparation, so a
/// call keeps the destination it was admitted with after a newer snapshot
/// replaces it.
///
/// It holds no secret, only the credential's name. The secret is resolved per
/// attempt from the snapshot's credentials, so rotating an external value
/// needs no new preparation. It also carries no endpoint policy verdict: dispatch screens
/// the prepared URL before each attempt.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "ProviderDeployment")]
pub struct PreparedDeployment(Arc<Prepared>);

/// The shared value behind [`PreparedDeployment`].
#[derive(Debug, PartialEq, Eq)]
struct Prepared {
    /// The deployment as the tenant configured it.
    deployment: ProviderDeployment,
    /// The supplier serving it.
    provider: Provider,
}

impl PreparedDeployment {
    /// The supplier this deployment is bound to.
    pub(crate) fn provider(&self) -> &Provider {
        &self.0.provider
    }

    /// Provider name of the deployment's adapter as it appears on the wire and
    /// in telemetry, never the operator-chosen deployment name nor the
    /// `builtin:` prefix of a credential identity.
    pub(crate) fn provider_name(&self) -> &'static str {
        self.adapter
            .builtin_provider()
            .map_or("openai_compatible", |provider| {
                provider.strip_prefix("builtin:").unwrap_or(provider)
            })
    }

    /// The parsed base URL of an `OpenAiCompatible` deployment; `None` for a
    /// built-in adapter.
    pub(crate) fn endpoint(&self) -> Option<&Url> {
        match self.provider() {
            Provider::Compatible(provider) => provider.endpoint(),
            Provider::OpenAi(_)
            | Provider::Anthropic(_)
            | Provider::Gemini(_)
            | Provider::Vertex(_)
            | Provider::Jev(_)
            | Provider::DeepSeek(_)
            | Provider::Mistral(_)
            | Provider::Meta(_)
            | Provider::Inactive => None,
        }
    }
}

impl From<ProviderDeployment> for PreparedDeployment {
    /// Prepares `deployment`, whose field types already validated its base URL
    /// and header name when it was built or decoded. A malformed stored value
    /// therefore fails decoding of the whole tenant snapshot before this
    /// conversion runs. Should a validated value still not convert, it is kept
    /// absent and dispatch refuses the attempts that need it.
    fn from(deployment: ProviderDeployment) -> Self {
        let provider = Provider::from(&deployment);
        Self(Arc::new(Prepared {
            deployment,
            provider,
        }))
    }
}

impl Deref for PreparedDeployment {
    type Target = ProviderDeployment;

    /// Reads the configured deployment.
    fn deref(&self) -> &ProviderDeployment {
        &self.0.deployment
    }
}

/// One credential as admitted: identity, lifecycle, and resolution inputs.
#[derive(Debug, Clone)]
pub struct GatewayCredentialSnapshot {
    /// Credential name.
    pub name: ProviderCredentialName,
    /// Provider identity.
    pub provider: ProviderId,
    /// Lifecycle state; the runtime fails closed on `Revoked`.
    pub state: ProviderCredentialState,
    /// Source-specific resolution inputs.
    pub source: GatewayCredentialSource,
    /// Operator assignment covering the source at admission; `None` when the
    /// binding or Vault path has no assignment, which fails closed.
    pub assignment: Option<CredentialAssignment>,
}

/// Operator-owned authority over one Environment binding or Vault path prefix.
///
/// Tenant input can neither create nor widen it. Administration checks it
/// before persistence and the resolver checks the admitted copy again before
/// dispatch, so both paths share [`Self::permits`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialAssignment {
    /// The only tenant that may use the source.
    pub tenant: DataTenantId,
    /// The only provider the source authenticates to.
    pub provider: ProviderId,
    /// Exact endpoint host an `OpenAiCompatible` deployment must target; an
    /// assignment without one is unusable by compatible deployments.
    #[serde(default)]
    pub host: Option<String>,
}

impl CredentialAssignment {
    /// Whether `tenant` may use this source for `provider`, and, when
    /// `deployment` is `OpenAiCompatible`, send it to its endpoint's host.
    ///
    /// Built-in adapters are bound by their reserved provider identity, so the
    /// host is not consulted for them.
    #[must_use]
    pub fn permits(
        &self,
        tenant: DataTenantId,
        provider: &ProviderId,
        deployment: Option<&PreparedDeployment>,
    ) -> bool {
        self.tenant == tenant
            && &self.provider == provider
            && deployment.is_none_or(|deployment| {
                deployment.adapter.builtin_provider().is_some()
                    || self
                        .host
                        .as_deref()
                        .zip(deployment.endpoint().and_then(Url::host_str))
                        .is_some_and(|(host, target)| host.eq_ignore_ascii_case(target))
            })
    }
}

/// Source-specific inputs the runtime uses to resolve credential plaintext.
#[derive(Debug, Clone)]
pub enum GatewayCredentialSource {
    /// Operator binding and its configured reference; `None` when the operator
    /// has since removed the binding, which fails closed at resolution.
    Environment {
        /// Tenant-selected binding name.
        binding: CredentialBindingName,
        /// Operator environment or file reference.
        secret: Option<SecretRef>,
    },
    /// External backend identity and opaque reference.
    ExternalSecret {
        /// Operator-declared backend identity.
        backend: SecretBackendName,
        /// Opaque backend reference.
        reference: ExternalSecretReference,
    },
    /// Tenant-submitted secret, opened from its stored envelope by the
    /// snapshot's loader after the load's transaction closed.
    ManagedSecret {
        /// This snapshot's preparation of the envelope, shared by every call
        /// routed on the snapshot.
        secret: Arc<ManagedSecretPreparation>,
    },
}

/// Completion of one snapshot's managed-secret preparation: pending until
/// the loader opens the envelope, then the opened key or the mapped failure.
///
/// A preparation completes once and never changes afterwards, so a call that
/// resolved it keeps the key its snapshot admitted. A changed credential
/// loads a new snapshot with its own preparation, which keeps an older
/// envelope's key out of it.
#[derive(Debug)]
pub struct ManagedSecretPreparation(watch::Sender<Option<Result<SecretString, CredentialError>>>);

impl ManagedSecretPreparation {
    /// A preparation its loader has not completed yet.
    #[must_use]
    pub fn pending() -> Self {
        Self(watch::Sender::new(None))
    }

    /// A preparation already completed with `result`.
    #[must_use]
    pub fn completed(result: Result<SecretString, CredentialError>) -> Self {
        Self(watch::Sender::new(Some(result)))
    }

    /// Completes the preparation with `result` unless it already completed,
    /// waking every call waiting on it.
    pub fn complete(&self, result: Result<SecretString, CredentialError>) {
        self.0.send_if_modified(|slot| {
            let pending = slot.is_none();
            if pending {
                *slot = Some(result);
            }
            pending
        });
    }

    /// The completed result, or `None` while the preparation is pending.
    #[must_use]
    pub fn result(&self) -> Option<Result<SecretString, CredentialError>> {
        self.0.borrow().clone()
    }

    /// Waits for the preparation to complete and returns its result; the
    /// caller bounds the wait with its own deadline.
    ///
    /// # Errors
    /// Returns the mapped failure the preparation completed with.
    pub async fn wait(&self) -> Result<SecretString, CredentialError> {
        let mut completed = self.0.subscribe();
        let result = completed
            .wait_for(Option::is_some)
            .await
            .map_or(None, |slot| slot.clone());
        result.unwrap_or(Err(CredentialError::Pending))
    }
}
