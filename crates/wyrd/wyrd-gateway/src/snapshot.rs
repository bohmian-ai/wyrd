//! Immutable tenant configuration admitted for one gateway call.
//!
//! `wyrd-server` reads these values from tenant Postgres at admission and the
//! gateway executes against them unchanged, so a concurrent administrative
//! replacement affects only newly admitted calls.

use std::sync::Arc;

use secrecy::SecretString;
use serde::Deserialize;
use tokio::sync::watch;
use url::Url;
use wyrd_spec::DataTenantId;
use wyrd_spec::gateway::{
    ExternalSecretReference, GatewayCapturePolicy, GatewayFallbackPolicy, GatewayGovernancePolicy,
    ProviderAdapter, ProviderCredentialState, ProviderDeployment,
};
use wyrd_spec::ids::{
    CredentialBindingName, ProviderCredentialName, ProviderDeploymentName, ProviderId,
    SecretBackendName,
};
use wyrd_spec::security::SecretRef;

use crate::{CredentialError, PriceCatalog};

/// Complete gateway configuration of one tenant at call admission.
#[derive(Debug, Clone)]
pub struct GatewayTenantSnapshot {
    /// Deployments ordered by name.
    pub deployments: Vec<ProviderDeployment>,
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
    pub fn deployment(&self, name: &ProviderDeploymentName) -> Option<&ProviderDeployment> {
        self.deployments
            .iter()
            .find(|deployment| &deployment.name == name)
    }

    /// Finds the credential named `name`, if the tenant has one.
    #[must_use]
    pub fn credential(&self, name: &ProviderCredentialName) -> Option<&GatewayCredentialSnapshot> {
        self.credentials
            .iter()
            .find(|credential| &credential.name == name)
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
    /// `adapter` is `OpenAiCompatible`, send it to that base URL's host.
    ///
    /// Built-in adapters are bound by their reserved provider identity, so the
    /// host is not consulted for them.
    #[must_use]
    pub fn permits(
        &self,
        tenant: DataTenantId,
        provider: &ProviderId,
        adapter: Option<&ProviderAdapter>,
    ) -> bool {
        self.tenant == tenant
            && &self.provider == provider
            && match adapter {
                Some(ProviderAdapter::OpenAiCompatible { base_url }) => {
                    let target = Url::parse(base_url.as_str()).ok();
                    let target = target.as_ref().and_then(Url::host_str);
                    self.host
                        .as_deref()
                        .zip(target)
                        .is_some_and(|(host, target)| host.eq_ignore_ascii_case(target))
                }
                _ => true,
            }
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
