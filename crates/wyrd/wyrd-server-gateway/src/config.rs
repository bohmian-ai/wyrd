//! Operator gateway configuration: credential bindings, secret backends,
//! built-in provider endpoint overrides, and background price-catalog settings.

use std::collections::BTreeMap;
use std::env;

use serde::Deserialize;
use url::Url;
use wyrd_gateway::{CredentialAssignment, CredentialResolver, VaultBackend};
use wyrd_server_foundation::ConfigError;
use wyrd_spec::gateway::{ExternalSecretReference, ProviderCredentialSourceView};
use wyrd_spec::ids::{CredentialBindingName, SecretBackendName};
use wyrd_spec::security::SecretRef;

/// Tenants name only what the operator declares here: an `Environment`
/// credential selects a binding key, never a raw variable or path, and an
/// `ExternalSecret` credential selects a declared Vault backend and a path
/// inside one of its assigned prefixes. Every binding and prefix is assigned
/// to exactly one tenant and provider.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// Named bindings, each an environment variable or mounted secret file.
    #[serde(default)]
    pub credential_bindings: BTreeMap<CredentialBindingName, GatewayCredentialBinding>,
    /// Vault KV v2 backends tenants may reference.
    #[serde(default)]
    pub secret_backends: BTreeMap<SecretBackendName, VaultBackendConfig>,
    /// Base URL overrides of the built-in provider adapters, so a local
    /// development server reaches local provider fixtures. Every override is
    /// still screened by the deployment's endpoint policy, and production
    /// refuses any override at boot.
    #[serde(default)]
    pub endpoints: wyrd_gateway::BuiltinEndpoints,
    /// Background price catalog source and refresh interval.
    #[serde(default)]
    pub price_catalog: GatewayPriceCatalogConfig,
}

/// `[gateway.price_catalog]`: where and how often the server refreshes the
/// genai-prices catalog that prices models a tenant does not price itself.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayPriceCatalogConfig {
    /// Catalog document URL; the public genai-prices `data_slim.json` by
    /// default.
    #[serde(default = "GatewayPriceCatalogConfig::default_url")]
    pub url: Url,
    /// Seconds between refreshes; hourly by default.
    #[serde(default = "GatewayPriceCatalogConfig::default_interval")]
    pub refresh_interval_seconds: std::num::NonZeroU64,
}

impl GatewayPriceCatalogConfig {
    /// The public genai-prices v2 catalog.
    fn default_url() -> Url {
        Url::parse(
            "https://raw.githubusercontent.com/pydantic/genai-prices/main/prices/new_data/v2/data_slim.json",
        )
        .expect("the default price catalog URL parses")
    }

    /// One hour.
    const fn default_interval() -> std::num::NonZeroU64 {
        std::num::NonZeroU64::new(3_600).expect("3600 is non-zero")
    }
}

impl GatewayPriceCatalogConfig {
    /// A refresh aimed at an unreachable local address, so a test replica
    /// that runs gateway background work never reaches the public catalog.
    ///
    /// # Panics
    /// Never: the address is a literal URL.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn offline_for_test() -> Self {
        Self {
            url: Url::parse("http://127.0.0.1:1/prices.json").expect("the literal URL parses"),
            ..Self::default()
        }
    }
}

impl Default for GatewayPriceCatalogConfig {
    /// The public genai-prices `data_slim.json`, refreshed hourly in the
    /// background; calls never fetch prices themselves.
    fn default() -> Self {
        Self {
            url: Self::default_url(),
            refresh_interval_seconds: Self::default_interval(),
        }
    }
}

/// One operator Environment binding and its assignment.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayCredentialBinding {
    /// Environment variable or mounted-file source of the credential.
    pub secret: SecretRef,
    /// Tenant, provider, and optional compatible host allowed to use it.
    pub assignment: CredentialAssignment,
}

/// One operator-declared Vault KV v2 backend.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultBackendConfig {
    /// Vault base address; `https` is required in production.
    pub address: Url,
    /// KV v2 mount path; never tenant input.
    pub mount: String,
    /// Environment or mounted-file token source, re-read on every resolution.
    pub token: SecretRef,
    /// Optional Vault namespace.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional environment or mounted-file PEM bundle replacing platform
    /// trust roots.
    #[serde(default)]
    pub ca_cert: Option<SecretRef>,
    /// Assigned path prefixes; a referenced path must fall within one.
    #[serde(default)]
    pub paths: BTreeMap<String, CredentialAssignment>,
}

impl GatewayConfig {
    /// Rejects invalid bindings and backends so the server fails boot.
    ///
    /// Production may not override built-in provider endpoints. Secrets must
    /// be non-empty env or file references; backend addresses
    /// must be base URLs using `https` (or `http` outside production); mounts
    /// and prefixes must satisfy the Vault path grammar; and no assigned
    /// prefix may contain another, so each path has one owner.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] naming the first invalid member.
    pub fn validate(&self, production: bool) -> Result<(), ConfigError> {
        let invalid = |field: String, reason: &str| ConfigError::Invalid {
            message: format!("{field} {reason}"),
        };
        if production && self.endpoints != wyrd_gateway::BuiltinEndpoints::default() {
            return Err(invalid(
                "gateway.endpoints".to_owned(),
                "must not override provider endpoints in production",
            ));
        }
        for (name, binding) in &self.credential_bindings {
            if !local_secret(&binding.secret) {
                return Err(invalid(
                    format!("gateway.credential_bindings.{name}.secret"),
                    "must be a non-empty env or file secret reference",
                ));
            }
        }
        for (name, backend) in &self.secret_backends {
            let field = |member: &str| format!("gateway.secret_backends.{name}.{member}");
            let scheme = backend.address.scheme();
            if backend.address.cannot_be_a_base()
                || !(scheme == "https" || (scheme == "http" && !production))
            {
                return Err(invalid(
                    field("address"),
                    "must be an https base URL (http only outside production)",
                ));
            }
            if !ExternalSecretReference::is_valid_path(&backend.mount) {
                return Err(invalid(field("mount"), "must be a valid Vault path"));
            }
            if !local_secret(&backend.token)
                || backend.ca_cert.as_ref().is_some_and(|ca| !local_secret(ca))
            {
                return Err(invalid(
                    field("token"),
                    "and ca_cert must be non-empty env or file secret references",
                ));
            }
            for prefix in backend.paths.keys() {
                let overlaps = backend
                    .paths
                    .keys()
                    .any(|other| other != prefix && within(other, prefix));
                if !ExternalSecretReference::is_valid_path(prefix) || overlaps {
                    return Err(invalid(
                        field(&format!("paths.{prefix}")),
                        "must be a valid Vault path that contains no other assigned prefix",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Operator assignment covering a credential source, if any.
    ///
    /// A binding carries its own assignment; a Vault reference is covered by
    /// the single assigned prefix of its backend that contains its path.
    #[must_use]
    pub fn assignment(
        &self,
        source: &ProviderCredentialSourceView,
    ) -> Option<&CredentialAssignment> {
        match source {
            ProviderCredentialSourceView::Environment { binding } => self
                .credential_bindings
                .get(binding)
                .map(|binding| &binding.assignment),
            ProviderCredentialSourceView::ExternalSecret { backend, reference } => self
                .secret_backends
                .get(backend)?
                .paths
                .iter()
                .find(|(prefix, _)| within(reference.path(), prefix))
                .map(|(_, assignment)| assignment),
            // A managed secret has no operator binding or path: its authority
            // is the submitting tenant, bound into the sealed payload.
            ProviderCredentialSourceView::ManagedSecret => None,
        }
    }

    /// Builds the runtime credential resolver over every declared backend.
    ///
    /// Reads each backend's CA bundle once; tokens are read per resolution.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] when a CA bundle is unreadable or does
    /// not parse, or a backend client cannot be built.
    pub fn credential_resolver(&self) -> Result<CredentialResolver, ConfigError> {
        self.secret_backends
            .iter()
            .map(|(name, backend)| {
                let failed = || ConfigError::Invalid {
                    message: format!(
                        "gateway.secret_backends.{name}.ca_cert must be a readable PEM bundle"
                    ),
                };
                let ca_cert = match &backend.ca_cert {
                    Some(SecretRef::Env { name }) => {
                        Some(env::var(name).map_err(|_| failed())?.into_bytes())
                    }
                    Some(SecretRef::File { path }) => {
                        Some(std::fs::read(path).map_err(|_| failed())?)
                    }
                    Some(_) => return Err(failed()),
                    None => None,
                };
                let vault = VaultBackend::new(
                    backend.address.clone(),
                    &backend.mount,
                    backend.token.clone(),
                    backend.namespace.clone(),
                    ca_cert.as_deref(),
                )
                .map_err(|_| failed())?;
                Ok((name.clone(), vault))
            })
            .collect::<Result<_, _>>()
            .map(CredentialResolver::new)
    }
}

/// Whether `source` is a structurally valid env or file reference.
fn local_secret(source: &SecretRef) -> bool {
    matches!(source, SecretRef::Env { .. } | SecretRef::File { .. }) && source.validate().is_ok()
}

/// Whether Vault `path` equals `prefix` or lies beneath it segment-wise.
fn within(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}
