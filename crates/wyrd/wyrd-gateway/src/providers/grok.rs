//! xAI Grok: bearer authentication, its own endpoint and catalog prices, and the
//! `OpenAI` Responses protocol for calls it is told not to store.

use skald_providers::OpenAiClient;
use skald_providers::auth::OpenAiAuth;
use skald_spec::ProviderName;
use skald_spec::wire::openai_responses::OpenAiResponsesToolChoiceView;
use wyrd_spec::gateway::ProviderAuth;

use super::Connection;
use crate::protocols::UnsupportedRequest;
use crate::protocols::openai::responses;
use crate::request::RequestJson;

/// A deployment served by xAI itself.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Grok {
    /// Whether the deployment uses bearer authentication, the only style xAI
    /// accepts.
    accepted: bool,
}

impl Grok {
    /// Catalog provider id of Grok models.
    pub(super) const CATALOG_ID: &'static str = "x-ai";

    /// Public API base, including its `/v1` segment.
    const BASE_URL: &'static str = "https://api.grok.com/v1";

    /// Binds a deployment authenticating with `auth`.
    pub(super) fn new(auth: &ProviderAuth) -> Self {
        Self {
            accepted: matches!(auth, ProviderAuth::Bearer { .. }),
        }
    }

    /// No Agent Prompt may name Grok as its initial target.
    pub(super) const fn answers_prompt(_: &ProviderName) -> bool {
        false
    }

    /// Checks that a native Responses `body`, the only operation Grok serves,
    /// neither stores nor reads anything at xAI and starts no tool xAI runs.
    ///
    /// xAI keeps the input and answer of a request that does not say otherwise,
    /// so the caller must decide: an absent or null `store` is refused rather
    /// than sent or filled in. An accepted body is sent whole, `store` included.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming `store` unless it is `false`,
    /// `search_parameters`, which starts a paid search without a tool,
    /// `tool_choice` unless it is a mode or one function, `input` when it names
    /// something stored, and what [`responses::stateless`] returns.
    pub(super) fn check(body: &RequestJson) -> Result<(), UnsupportedRequest> {
        if body.member("store").and_then(|store| store.as_bool()) != Some(false) {
            return Err(UnsupportedRequest::new(
                "store",
                "must be false: Grok stores the request and its answer otherwise",
            ));
        }
        if body
            .member("search_parameters")
            .is_some_and(|search| !search.is_null())
        {
            return Err(UnsupportedRequest::new(
                "search_parameters",
                "starts a search Grok runs and charges for, which is not supported",
            ));
        }
        let request = responses::stateless(body, "Grok")?;
        if !matches!(
            request.tool_choice,
            None | Some(
                OpenAiResponsesToolChoiceView::Mode(_) | OpenAiResponsesToolChoiceView::Function(_)
            )
        ) {
            return Err(UnsupportedRequest::new(
                "tool_choice",
                "must be auto, none, required or one function",
            ));
        }
        if responses::needs_stored(body) {
            return Err(UnsupportedRequest::new(
                "input",
                "names a file, or an item without its content, stored at the provider; send the content",
            ));
        }
        Ok(())
    }

    /// Authenticates an `OpenAI` protocol client for one attempt over
    /// `connection`.
    ///
    /// Returns `None` when the provider does not accept the deployment's
    /// authentication or the attempt has no credential.
    pub(crate) fn client(&self, connection: &Connection<'_>) -> Option<OpenAiClient> {
        Some(OpenAiClient::with_transport(
            self.auth(connection)?,
            connection.transport.clone(),
            connection.retry.clone(),
        ))
    }

    /// The attempt's credential bound to xAI's own endpoint, never the `OpenAI`
    /// default, unless `connection` configures another.
    ///
    /// Returns `None` under the conditions [`Self::client`] states.
    fn auth(&self, connection: &Connection<'_>) -> Option<OpenAiAuth> {
        if !self.accepted {
            return None;
        }
        let base = connection.base.unwrap_or(Self::BASE_URL);
        Some(OpenAiAuth::new(connection.key()?).with_base_url(base))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use skald_providers::{HttpTransport, RetryPolicy, TransportConfig};

    use super::*;
    use crate::credential::ProviderSecret;
    use crate::protocols::anthropic::AnthropicBetas;

    /// Without an override the key goes to xAI's own HTTPS host, which a loopback
    /// receiver cannot show, and never to the `OpenAI` default.
    ///
    /// # Panics
    /// Panics when the destination or the bearer header differs.
    #[test]
    fn production_requests_go_to_grok_over_https() {
        let secret = ProviderSecret::new("sk-grok".to_owned().into());
        let transport = HttpTransport::new(TransportConfig::default()).expect("transport builds");
        let credential = serde_json::from_value(json!({"bearer": {"credential": "key"}}));
        let auth = Grok::new(&credential.expect("auth decodes"))
            .auth(&Connection {
                base: None,
                credential: Some(&secret),
                model: "grok-4.7",
                transport: &transport,
                retry: &RetryPolicy::default(),
                betas: AnthropicBetas::default(),
            })
            .expect("bearer authentication is accepted");
        // The client appends `/responses`, as the served journeys observe.
        assert_eq!(auth.base_url(), "https://api.grok.com/v1");
        let headers = auth.headers().expect("headers build");
        assert_eq!(headers.len(), 1, "only the supplier's own credential");
        assert_eq!(headers["authorization"], "Bearer sk-grok");
    }

    /// Only an explicit `store: false` passes, whichever way the body is written.
    /// Of a repeated member the last counts, and it alone is sent.
    ///
    /// # Panics
    /// Panics when a body is judged or sent otherwise.
    #[test]
    fn storage_must_be_declined_explicitly() {
        for (body, accepted) in [
            (r#"{"model":"d/m","input":"hi","store":false}"#, true),
            (r#"{"model": "d/m", "input": "hi", "store": false}"#, true),
            (r#"{"model":"d/m","input":"hi","\u0073tore":false}"#, true),
            (
                r#"{"model":"d/m","input":"hi","store":true,"store":false}"#,
                true,
            ),
            (
                r#"{"model":"d/m","input":"hi","store":false,"store":true}"#,
                false,
            ),
            (r#"{"model":"d/m","input":"hi"}"#, false),
            (r#"{"model":"d/m","input":"hi","store":null}"#, false),
            (r#"{"model":"d/m","input":"hi","store":true}"#, false),
            (r#"{"model":"d/m","input":"hi","store":"false"}"#, false),
            (r#"{"model":"d/m","input":"hi","store":0}"#, false),
        ] {
            let parsed = RequestJson::parse(body.into()).expect("body parses");
            let judged = Grok::check(&parsed).map_err(|error| error.field);
            let expected = if accepted {
                Ok(())
            } else {
                Err("store".to_owned())
            };
            assert_eq!(judged, expected, "{body}");
            if accepted {
                let sent = parsed.to_json(Some("m")).expect("encodes");
                let sent = String::from_utf8(sent).expect("text");
                assert_eq!(sent.matches("store").count(), 1, "{sent}");
                let sent: Value = serde_json::from_str(&sent).expect("json");
                assert_eq!(sent, json!({"model": "m", "input": "hi", "store": false}));
            }
        }
    }

    /// Requests reading stored state or starting a tool xAI runs are refused
    /// under the member at fault, and a caller-replayed tool turn, encrypted
    /// reasoning included, is not.
    ///
    /// # Panics
    /// Panics when a request is accepted or refused otherwise.
    #[test]
    fn stored_state_and_hosted_tools_are_refused() {
        let user = json!({"role": "user", "content": "hi"});
        let call = json!({"type": "function_call", "id": "fc_1", "call_id": "c", "name": "f",
            "arguments": "{}"});
        let result = json!({"type": "function_call_output", "call_id": "c", "output": "1"});
        let sealed = json!({"type": "reasoning", "id": "rs_1", "summary": [],
            "encrypted_content": "gAAA"});
        let reasoning = |extra: Value| {
            let mut item = json!({"type": "reasoning", "id": "rs_1", "summary": []});
            for (name, value) in extra.as_object().expect("object") {
                item[name] = value.clone();
            }
            json!({"input": [user, item]})
        };
        let summary = json!([{"type": "summary_text", "text": "thought"}]);
        let file = json!({"type": "input_file", "file_id": "f"});
        let function = json!({"type": "function", "name": "f"});
        let allowed = json!({"type": "allowed_tools", "mode": "auto",
            "tools": [{"type": "web_search"}]});
        let mcp = json!({"type": "mcp", "server_label": "s", "server_url": "https://s.example"});
        let cases = [
            (json!({"input": [user, sealed, call, result]}), None),
            (json!({"tools": [function], "tool_choice": function}), None),
            (
                json!({"tools": [function], "tool_choice": "required"}),
                None,
            ),
            (
                json!({"previous_response_id": null, "search_parameters": null}),
                None,
            ),
            (
                json!({"previous_response_id": "r"}),
                Some("previous_response_id"),
            ),
            (json!({"conversation": "c"}), Some("conversation")),
            (json!({"prompt": {"id": "p"}}), Some("prompt")),
            (json!({"background": true}), Some("background")),
            (
                json!({"search_parameters": {"mode": "auto"}}),
                Some("search_parameters"),
            ),
            (reasoning(json!({"encrypted_content": "gAAA"})), None),
            (reasoning(json!({})), Some("input")),
            (reasoning(json!({"summary": summary})), Some("input")),
            (reasoning(json!({"encrypted_content": null})), Some("input")),
            (reasoning(json!({"encrypted_content": ""})), Some("input")),
            (reasoning(json!({"encrypted_content": " "})), Some("input")),
            (
                reasoning(json!({"encrypted_content": "", "summary": summary})),
                Some("input"),
            ),
            (reasoning(json!({"encrypted_content": 7})), Some("body")),
            (
                json!({"input": [{"role": "user", "content": [file]}]}),
                Some("input"),
            ),
            (json!({"input": [file]}), Some("input[0]")),
            (
                json!({"input": [{"type": "item_reference", "id": "i"}]}),
                Some("body"),
            ),
            (
                json!({"prompt_cache_options": {"comparison_response_id": "r"}}),
                Some("input"),
            ),
            (
                json!({"tools": [function, {"type": "web_search_preview"}]}),
                Some("tools[1]"),
            ),
            (
                json!({"tools": [{"type": "code_interpreter"}]}),
                Some("tools[0]"),
            ),
            (
                json!({"tools": [{"type": "file_search", "vector_store_ids": ["v"]}]}),
                Some("tools[0]"),
            ),
            (json!({"tools": [mcp]}), Some("tools[0]")),
            (json!({"tools": [{"type": "web_search"}]}), Some("body")),
            (json!({"tools": [{"type": "x_search"}]}), Some("body")),
            (json!({"tool_choice": allowed}), Some("tool_choice")),
            (
                json!({"tool_choice": {"type": "code_interpreter"}}),
                Some("tool_choice"),
            ),
        ];
        for (members, field) in cases {
            let mut body = json!({"model": "grok-4.7", "input": "hi", "store": false});
            for (name, value) in members.as_object().expect("object") {
                body[name] = value.clone();
            }
            let judged = Grok::check(&RequestJson::from(body)).map_err(|error| error.field);
            let expected = field.map_or(Ok(()), |field| Err(field.to_owned()));
            assert_eq!(judged, expected, "{members}");
        }
    }
}
