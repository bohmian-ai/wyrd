//! The deployment's optional billing authority (`[billing]`, `WYRD_BILLING_*`).

use std::path::PathBuf;

use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use url::Url;
use wyrd_server_foundation::ConfigError;
use wyrd_server_platform::BillingSettings;
use wyrd_spec::auth::is_bare_http_origin;
use wyrd_spec::subscription::SubscriptionCatalog;

use super::{env_opt, load_env_secret};

/// The billing authority that charges for hosted plans.
///
/// Entirely unset, the deployment sells nothing: no subscription route, no
/// session capability and no outbound call. Any one field set makes the whole
/// section required, so a half-configured server refuses to start. Usage
/// prices never turn billing on. Both secrets come from the environment or a
/// file (`WYRD_BILLING_TOKEN_FILE` or `WYRD_BILLING_TOKEN`,
/// `WYRD_BILLING_NOTICE_SECRET_FILE` or `WYRD_BILLING_NOTICE_SECRET`), never
/// TOML. `Debug` prints both redacted.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingConfig {
    /// Origin of the authority's server-to-server API
    /// (`WYRD_BILLING_AUTHORITY_ORIGIN`).
    #[serde(default)]
    pub authority_origin: Option<String>,
    /// Origin of the authority's checkout pages
    /// (`WYRD_BILLING_CHECKOUT_ORIGIN`); no other address is ever returned to
    /// a browser.
    #[serde(default)]
    pub checkout_origin: Option<String>,
    /// JSON `SubscriptionCatalog` of the plans sold
    /// (`WYRD_BILLING_CATALOG_FILE`).
    #[serde(default)]
    pub catalog_file: Option<PathBuf>,
    /// Bearer token presented to the authority; environment or file only.
    #[serde(skip)]
    pub token: Option<SecretString>,
    /// Key of the authority's notice signatures; environment or file only.
    #[serde(skip)]
    pub notice_secret: Option<SecretString>,
}

impl BillingConfig {
    /// Validates the section into the authority it configures; `None` when it
    /// is entirely unset.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] naming the first missing or invalid
    /// field: an origin that is not a bare `http(s)` origin (`https` only in
    /// production), an empty secret, or a catalog file that cannot be read,
    /// decoded or sold from.
    pub fn resolve(&self, production: bool) -> Result<Option<BillingSettings>, ConfigError> {
        if self.authority_origin.is_none()
            && self.checkout_origin.is_none()
            && self.catalog_file.is_none()
            && self.token.is_none()
            && self.notice_secret.is_none()
        {
            return Ok(None);
        }
        let invalid = |message: String| ConfigError::Invalid {
            message: format!("billing: {message}"),
        };
        let required = |name: &str| invalid(format!("{name} is required once [billing] is set"));
        let origin = |name: &str, value: &Option<String>| {
            let value = value.as_deref().ok_or_else(|| required(name))?;
            Url::parse(value)
                .ok()
                .filter(|url| {
                    is_bare_http_origin(value) && (!production || url.scheme() == "https")
                })
                .ok_or_else(|| {
                    invalid(format!(
                        "{name} must be a bare https origin (http only outside production)"
                    ))
                })
        };
        let secret = |name: &str, value: &Option<SecretString>| {
            value
                .clone()
                .filter(|secret| !secret.expose_secret().trim().is_empty())
                .ok_or_else(|| required(name))
        };
        let path = self
            .catalog_file
            .as_deref()
            .ok_or_else(|| required("catalog_file (WYRD_BILLING_CATALOG_FILE)"))?;
        let catalog: SubscriptionCatalog = std::fs::read(path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
            .and_then(|catalog: SubscriptionCatalog| {
                catalog.validate().map_err(|error| error.to_string())?;
                Ok(catalog)
            })
            .map_err(|reason| invalid(format!("catalog_file {}: {reason}", path.display())))?;
        Ok(Some(BillingSettings {
            authority: origin(
                "authority_origin (WYRD_BILLING_AUTHORITY_ORIGIN)",
                &self.authority_origin,
            )?,
            checkout_origin: origin(
                "checkout_origin (WYRD_BILLING_CHECKOUT_ORIGIN)",
                &self.checkout_origin,
            )?,
            token: secret("the authority token (WYRD_BILLING_TOKEN_FILE)", &self.token)?,
            notice_secret: secret(
                "the notice secret (WYRD_BILLING_NOTICE_SECRET_FILE)",
                &self.notice_secret,
            )?,
            catalog,
        }))
    }

    /// Applies `WYRD_BILLING_*` overrides and secrets.
    ///
    /// # Errors
    /// Returns [`ConfigError::EmptyEnvVar`] for an empty override,
    /// [`ConfigError::ConflictingEnvVars`] when a secret is given both inline
    /// and as a file, and [`ConfigError::Invalid`] when a secret file is
    /// refused.
    pub(super) fn apply_env(&mut self) -> Result<(), ConfigError> {
        for (key, field) in [
            ("WYRD_BILLING_AUTHORITY_ORIGIN", &mut self.authority_origin),
            ("WYRD_BILLING_CHECKOUT_ORIGIN", &mut self.checkout_origin),
        ] {
            if let Some(value) = env_opt(key)? {
                *field = Some(value);
            }
        }
        if let Some(value) = env_opt("WYRD_BILLING_CATALOG_FILE")? {
            self.catalog_file = Some(value.into());
        }
        for (file, inline, field) in [
            (
                "WYRD_BILLING_TOKEN_FILE",
                "WYRD_BILLING_TOKEN",
                &mut self.token,
            ),
            (
                "WYRD_BILLING_NOTICE_SECRET_FILE",
                "WYRD_BILLING_NOTICE_SECRET",
                &mut self.notice_secret,
            ),
        ] {
            if let Some(secret) = load_env_secret(file, inline)? {
                *field = Some(secret);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use super::*;

    /// One edit of a complete section, given a directory to write files in.
    type Change = fn(&mut BillingConfig, &Path);

    /// A complete section reading the catalog at `path`.
    fn complete(path: &Path) -> BillingConfig {
        BillingConfig {
            authority_origin: Some("https://billing.example.com".to_owned()),
            checkout_origin: Some("https://pay.example.com".to_owned()),
            catalog_file: Some(path.to_owned()),
            token: Some("authority-token-value".to_owned().into()),
            notice_secret: Some("notice-secret-value".to_owned().into()),
        }
    }

    /// Billing is off when unset and never half on: each missing or untrusted
    /// field stops the server at startup, and no secret reaches a log.
    ///
    /// # Panics
    /// Panics when an unset section resolves to an authority, a defect is
    /// accepted, or a secret is printed.
    #[test]
    fn billing_is_absent_or_complete() {
        assert!(
            BillingConfig::default()
                .resolve(true)
                .expect("unset")
                .is_none()
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("catalog.json");
        let plan = |name: &str, fee: &str, rate: &str| {
            serde_json::json!({ "name": name, "label": name, "resources": {}, "pricing": {
                "currency": "USD", "base_fee": fee, "bifrost_ingress": { "included_bytes": 1,
                "overage": { "amount": rate, "per_bytes": 1_073_741_824 } } } })
        };
        let catalog = |plans: &[serde_json::Value]| {
            serde_json::json!({ "revision": "r1", "free": plan("free", "0", "0"), "plans": plans })
                .to_string()
        };
        std::fs::write(&path, catalog(&[plan("team", "49", "1")])).expect("catalog writes");
        let settings = complete(&path)
            .resolve(true)
            .expect("complete")
            .expect("configured");
        for printed in [format!("{:?}", complete(&path)), format!("{settings:?}")] {
            assert!(!printed.contains("-value"), "{printed}");
        }

        let broken = dir.path().join("empty.json");
        std::fs::write(&broken, catalog(&[])).expect("catalog writes");
        let defects: [(&str, Change); 9] = [
            ("authority_origin", |c, _| c.authority_origin = None),
            ("authority_origin", |c, _| {
                c.authority_origin = Some("http://billing.example.com".to_owned());
            }),
            ("checkout_origin", |c, _| c.checkout_origin = None),
            ("checkout_origin", |c, _| {
                c.checkout_origin = Some("https://pay.example.com/x?y=1".to_owned());
            }),
            ("authority token", |c, _| c.token = None),
            ("notice secret", |c, _| {
                c.notice_secret = Some(" ".to_owned().into());
            }),
            ("catalog_file", |c, _| c.catalog_file = None),
            ("catalog_file", |c, _| {
                c.catalog_file = Some("/nonexistent".into());
            }),
            ("plans", |c, broken| {
                c.catalog_file = Some(broken.to_owned());
            }),
        ];
        for (field, change) in defects {
            let mut config = complete(&path);
            change(&mut config, &broken);
            let error = config.resolve(true).expect_err(field).to_string();
            assert!(error.contains(field), "{field}: {error}");
        }
    }

    /// The published environment names configure the section.
    ///
    /// # Panics
    /// Panics when an override is refused or does not reach its field.
    #[test]
    fn billing_reads_its_environment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let token = dir.path().join("token");
        std::fs::write(&token, "authority-token").expect("token writes");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600))
            .expect("token is owner-only");
        temp_env::with_vars(
            [
                ("WYRD_BILLING_AUTHORITY_ORIGIN", Some("http://127.0.0.1:1")),
                ("WYRD_BILLING_CHECKOUT_ORIGIN", Some("http://127.0.0.1:2")),
                ("WYRD_BILLING_CATALOG_FILE", Some("/catalog.json")),
                ("WYRD_BILLING_TOKEN_FILE", token.to_str()),
                ("WYRD_BILLING_TOKEN", None),
                ("WYRD_BILLING_NOTICE_SECRET_FILE", None),
                ("WYRD_BILLING_NOTICE_SECRET", Some("notice")),
            ],
            || {
                let mut config = BillingConfig::default();
                config.apply_env().expect("environment applies");
                assert_eq!(
                    config.authority_origin.as_deref(),
                    Some("http://127.0.0.1:1")
                );
                assert_eq!(
                    config.checkout_origin.as_deref(),
                    Some("http://127.0.0.1:2")
                );
                assert_eq!(
                    config.catalog_file.as_deref(),
                    Some(Path::new("/catalog.json"))
                );
                assert_eq!(
                    config.token.expect("token").expose_secret(),
                    "authority-token"
                );
                assert_eq!(
                    config.notice_secret.expect("secret").expose_secret(),
                    "notice"
                );
            },
        );
    }
}
