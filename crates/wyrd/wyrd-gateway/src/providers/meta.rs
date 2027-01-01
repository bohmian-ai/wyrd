//! Meta: bearer authentication, its own endpoint and catalog prices, and
//! `OpenAI` Chat Completions alone, without stop sequences.
//!
//! Meta's terms forbid offering its models through a gateway without its
//! written authorization, also on a tenant's own key. Wyrd cannot verify one,
//! so the gateway guide tells administrators to hold it before they write a
//! deployment.

use skald_providers::OpenAiClient;
use skald_providers::auth::OpenAiAuth;
use skald_spec::ProviderName;
use wyrd_spec::gateway::ProviderAuth;

use super::Connection;
use crate::protocols::{UnsupportedRequest, Wire};
use crate::request::RequestJson;

/// A deployment served by Meta itself.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Meta {
    /// Whether the deployment uses bearer authentication, the only style
    /// Meta accepts.
    accepted: bool,
}

impl Meta {
    /// Catalog provider id of Meta models.
    pub(super) const CATALOG_ID: &'static str = "meta";

    /// Chat Completions, the one operation served.
    pub(super) const PROTOCOL: Wire = Wire::OpenAi;

    /// Public API base, including its `/v1` segment.
    const BASE_URL: &'static str = "https://api.meta.ai/v1";

    /// Member refused when set and withheld when null: Meta serves only
    /// reasoning models, which reject it.
    const WITHHELD: &'static str = "stop";

    /// Binds a deployment authenticating with `auth`.
    pub(super) fn new(auth: &ProviderAuth) -> Self {
        Self {
            accepted: matches!(auth, ProviderAuth::Bearer { .. }),
        }
    }

    /// No Agent Prompt may name Meta as its initial target.
    pub(super) const fn answers_prompt(_: &ProviderName) -> bool {
        false
    }

    /// Checks that `body` sets no stop sequence, and names the member withheld
    /// from what Meta is sent, so an explicit null never reaches it either.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming `stop` unless it is absent or null.
    pub(super) fn withheld(body: &RequestJson) -> Result<&'static str, UnsupportedRequest> {
        if body
            .member(Self::WITHHELD)
            .is_some_and(|stop| !stop.is_null())
        {
            return Err(UnsupportedRequest::new(
                Self::WITHHELD,
                "must be absent: Meta's reasoning models do not support stop sequences",
            ));
        }
        Ok(Self::WITHHELD)
    }

    /// Authenticates an `OpenAI` protocol client for one attempt over
    /// `connection`.
    ///
    /// Returns `None` when the provider does not accept the deployment's
    /// authentication or the attempt has no credential.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<OpenAiClient> {
        Some(connection.openai_client(self.auth(connection)?))
    }

    /// The attempt's credential bound to Meta's own endpoint unless
    /// `connection` configures another.
    ///
    /// Returns `None` under the conditions [`Self::client`] states.
    fn auth(&self, connection: &Connection<'_>) -> Option<OpenAiAuth> {
        if !self.accepted {
            return None;
        }
        connection.openai_auth(Self::BASE_URL)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use wyrd_spec::gateway::GatewayOperation;
    use wyrd_spec::ids::ModelId;

    use super::*;
    use crate::adapter::check;
    use crate::protocols::IngressDialect;
    use crate::providers::tests::assert_public_destination;
    use crate::snapshot::PreparedDeployment;

    /// Without an override the key goes to Meta's own HTTPS host, which a
    /// loopback receiver cannot show.
    ///
    /// # Panics
    /// Panics when the destination or the bearer header differs.
    #[test]
    fn production_requests_go_to_meta_over_https() {
        assert_public_destination(
            |auth, connection| Meta::new(auth).auth(connection),
            "https://api.meta.ai/v1",
        );
    }

    /// Stop sequences are refused for Meta alone, an explicit null is dropped
    /// rather than sent, and every other `OpenAI`-protocol supplier still
    /// accepts both.
    ///
    /// # Panics
    /// Panics when a request is accepted, refused or sent otherwise.
    #[test]
    fn stop_sequences_are_refused_for_meta_alone() {
        let model = ModelId::new("muse-spark-1.3").expect("model");
        let compatible = json!({"openai_compatible": {"base_url": "https://acme.example/v1"}});
        for adapter in [
            json!("meta"),
            json!("openai"),
            json!("deepseek"),
            json!("mistral"),
            compatible,
        ] {
            let deployment: PreparedDeployment =
                serde_json::from_value(json!({"name": "dep", "adapter": adapter, "auth": "none"}))
                    .expect("deployment decodes");
            for stop in [json!("END"), json!(["END"]), json!([]), Value::Null] {
                let body = json!({"model": "dep/muse-spark-1.3", "messages": [], "stop": stop});
                let body = RequestJson::from(body);
                let refused = check(
                    IngressDialect::OpenAi,
                    GatewayOperation::ChatCompletions,
                    false,
                    &body,
                    &deployment,
                    &model,
                    None,
                )
                .map(|_| ())
                .map_err(|error| error.field);
                let expected = if adapter == "meta" && !stop.is_null() {
                    Err("stop".to_owned())
                } else {
                    Ok(())
                };
                assert_eq!(refused, expected, "{adapter} {stop}");
            }
        }
        let body = RequestJson::from(json!({"model": "dep/m", "messages": [], "stop": null}));
        let withheld = Meta::withheld(&body).expect("null is absent");
        let sent = body
            .to_json_without(Some(withheld), Some("m"))
            .expect("encodes");
        let sent: Value = serde_json::from_slice(&sent).expect("json");
        assert_eq!(sent, json!({"model": "m", "messages": []}));
    }
}
