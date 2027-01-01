//! Mistral: bearer authentication, its own endpoint and catalog prices, and
//! `OpenAI` Chat Completions alone.

use skald_providers::OpenAiClient;
use skald_providers::auth::OpenAiAuth;
use skald_spec::ProviderName;
use wyrd_spec::gateway::ProviderAuth;

use super::Connection;
use crate::protocols::{UnsupportedRequest, Wire};
use crate::request::RequestJson;

/// A deployment served by Mistral itself.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Mistral {
    /// Whether the deployment uses bearer authentication, the only style
    /// Mistral accepts.
    accepted: bool,
}

impl Mistral {
    /// Catalog provider id of Mistral models.
    pub(super) const CATALOG_ID: &'static str = "mistral";

    /// Chat Completions, the one operation served.
    pub(super) const PROTOCOL: Wire = Wire::OpenAi;

    /// Public API base, including its `/v1` segment.
    const BASE_URL: &'static str = "https://api.mistral.ai/v1";

    /// Member withheld from every request: Mistral's request schema is closed
    /// and lacks it, and its last chunk reports usage without being asked.
    const WITHHELD: &'static str = "stream_options";

    /// Binds a deployment authenticating with `auth`.
    pub(super) fn new(auth: &ProviderAuth) -> Self {
        Self {
            accepted: matches!(auth, ProviderAuth::Bearer { .. }),
        }
    }

    /// No Agent Prompt may name Mistral as its initial target.
    pub(super) const fn answers_prompt(_: &ProviderName) -> bool {
        false
    }

    /// Checks that `body` asks for no stream option but usage, which Mistral
    /// always reports, and names the member withheld from what it is sent.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming `stream_options` when it turns on
    /// any other option or is not an object.
    pub(super) fn withheld(body: &RequestJson) -> Result<&'static str, UnsupportedRequest> {
        let honored = body.member(Self::WITHHELD).is_none_or(|options| {
            options.is_null()
                || options.as_object().is_some_and(|options| {
                    options.iter().all(|(name, value)| {
                        name == "include_usage" || value.is_null() || value.as_bool() == Some(false)
                    })
                })
        });
        if honored {
            Ok(Self::WITHHELD)
        } else {
            Err(UnsupportedRequest::new(
                Self::WITHHELD,
                "may only set include_usage: Mistral has no other stream option",
            ))
        }
    }

    /// Authenticates an `OpenAI` protocol client for one attempt over
    /// `connection`.
    ///
    /// Returns `None` when the provider does not accept the deployment's
    /// authentication or the attempt has no credential.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<OpenAiClient> {
        Some(connection.openai_client(self.auth(connection)?))
    }

    /// The attempt's credential bound to Mistral's own endpoint unless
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

    use super::*;
    use crate::providers::tests::assert_public_destination;

    /// Without an override the key goes to Mistral's own HTTPS host, which a
    /// loopback receiver cannot show.
    ///
    /// # Panics
    /// Panics when the destination or the bearer header differs.
    #[test]
    fn production_requests_go_to_mistral_over_https() {
        assert_public_destination(
            |auth, connection| Mistral::new(auth).auth(connection),
            "https://api.mistral.ai/v1",
        );
    }

    /// A usage request never reaches Mistral, whose schema lacks it, and an
    /// option it cannot honor is refused rather than dropped.
    ///
    /// # Panics
    /// Panics when a sent body or a refusal differs.
    #[test]
    fn stream_options_are_withheld_or_refused() {
        for (options, honored) in [
            (json!({"include_usage": true}), true),
            (
                json!({"include_usage": true, "include_obfuscation": false}),
                true,
            ),
            (Value::Null, true),
            (json!({"include_obfuscation": true}), false),
            (json!("usage"), false),
        ] {
            let body = json!({"model": "dep/m", "stream": true, "stream_options": options,
                "stop": ["END"], "messages": []});
            let body = RequestJson::parse(body.to_string().into()).expect("body parses");
            let withheld = Mistral::withheld(&body).map_err(|error| error.field);
            if !honored {
                assert_eq!(withheld, Err("stream_options".to_owned()), "{options}");
                continue;
            }
            let sent = body
                .to_json_without(withheld.ok(), Some("m"))
                .expect("encodes");
            let sent: Value = serde_json::from_slice(&sent).expect("json");
            let expected = json!({"model": "m", "stream": true, "stop": ["END"], "messages": []});
            assert_eq!(sent, expected, "{options}");
        }
    }
}
