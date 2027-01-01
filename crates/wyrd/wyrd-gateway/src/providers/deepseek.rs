//! `DeepSeek`: bearer authentication, its own endpoint and catalog prices, and
//! the `OpenAI` protocols without stored state.

use skald_providers::OpenAiClient;
use skald_providers::auth::OpenAiAuth;
use skald_spec::ProviderName;
use skald_spec::wire::openai_responses::{
    OpenAiResponseItemView, OpenAiResponsesInputItem, OpenAiResponsesInputView,
    OpenAiResponsesRequestView, OpenAiResponsesToolView,
};
use wyrd_spec::gateway::{GatewayOperation, ProviderAuth};

use super::Connection;
use crate::protocols::UnsupportedRequest;
use crate::request::RequestJson;

/// A deployment served by `DeepSeek` itself.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DeepSeek {
    /// Whether the deployment uses bearer authentication, the only style
    /// `DeepSeek` accepts.
    accepted: bool,
}

impl DeepSeek {
    /// Catalog provider id of `DeepSeek` models.
    pub(super) const CATALOG_ID: &'static str = "deepseek";

    /// Public API base. `DeepSeek` serves its routes without a `/v1` segment.
    const BASE_URL: &'static str = "https://api.deepseek.com";

    /// Member withheld from every request: `DeepSeek` stores nothing and does
    /// not support the switch.
    const WITHHELD: &'static str = "store";

    /// Binds a deployment authenticating with `auth`.
    pub(super) fn new(auth: &ProviderAuth) -> Self {
        Self {
            accepted: matches!(auth, ProviderAuth::Bearer { .. }),
        }
    }

    /// No Agent Prompt may name `DeepSeek` as its initial target.
    pub(super) const fn answers_prompt(_: &ProviderName) -> bool {
        false
    }

    /// Checks that `DeepSeek` can honor the native `body` of `operation`, and
    /// names the member withheld from what it is sent.
    ///
    /// `DeepSeek` silently ignores what it does not support, so a request
    /// relying on stored state or on a tool the provider runs is refused here
    /// instead of being answered without it.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming `store` unless it is absent, null
    /// or `false`, and for Responses what [`Self::stateless`] returns.
    pub(super) fn withheld(
        operation: GatewayOperation,
        body: &RequestJson,
    ) -> Result<&'static str, UnsupportedRequest> {
        if body
            .member(Self::WITHHELD)
            .is_some_and(|store| !store.is_null() && store.as_bool() != Some(false))
        {
            return Err(UnsupportedRequest::new(
                Self::WITHHELD,
                "must be false or absent: DeepSeek does not store responses",
            ));
        }
        if operation == GatewayOperation::Responses {
            Self::stateless(body)?;
        }
        Ok(Self::WITHHELD)
    }

    /// Checks that a Responses `body` carries its whole conversation and only
    /// functions the caller runs.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming `previous_response_id`,
    /// `conversation`, `prompt`, `background`, the first tool that is not a
    /// plain function, the first input item `DeepSeek` would ignore, or `body`
    /// when it is not a Responses request.
    fn stateless(body: &RequestJson) -> Result<(), UnsupportedRequest> {
        for stored in ["previous_response_id", "conversation", "prompt"] {
            if body.member(stored).is_some_and(|member| !member.is_null()) {
                return Err(UnsupportedRequest::new(
                    stored,
                    "refers to stored state, which DeepSeek does not keep; send the full input",
                ));
            }
        }
        if body
            .member("background")
            .is_some_and(|member| !member.is_null() && member.as_bool() != Some(false))
        {
            return Err(UnsupportedRequest::new(
                "background",
                "must be false or absent: DeepSeek does not store responses",
            ));
        }
        let request: OpenAiResponsesRequestView<'_> = body.view().map_err(|error| {
            UnsupportedRequest::new("body", format!("is not a valid Responses request: {error}"))
        })?;
        let hosted = request
            .tools
            .iter()
            .flatten()
            .position(|tool| !matches!(tool, OpenAiResponsesToolView::Function(_)));
        if let Some(index) = hosted {
            return Err(UnsupportedRequest::new(
                format!("tools[{index}]"),
                "must be a function: DeepSeek ignores other tools",
            ));
        }
        let OpenAiResponsesInputView::Items(items) = &request.input else {
            return Ok(());
        };
        let ignored = items.iter().position(|item| {
            !matches!(
                item,
                OpenAiResponsesInputItem::Easy { .. }
                    | OpenAiResponsesInputItem::Canonical(
                        OpenAiResponseItemView::Message { .. }
                            | OpenAiResponseItemView::FunctionCall {
                                namespace: None,
                                ..
                            }
                            | OpenAiResponseItemView::FunctionCallOutput { .. }
                            | OpenAiResponseItemView::Reasoning { .. }
                    )
            )
        });
        ignored.map_or(Ok(()), |index| {
            Err(UnsupportedRequest::new(
                format!("input[{index}]"),
                "must be a message, function call, function result or reasoning item",
            ))
        })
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

    /// The attempt's credential bound to `DeepSeek`'s own endpoint, never the
    /// `OpenAI` default, unless `connection` configures another.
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

    /// Without an override the key goes to `DeepSeek`'s own HTTPS host, which a
    /// loopback receiver cannot show, and never to the `OpenAI` default.
    ///
    /// # Panics
    /// Panics when the destination or the bearer header differs.
    #[test]
    fn production_requests_go_to_deepseek_over_https() {
        let secret = ProviderSecret::new("sk-deepseek".to_owned().into());
        let transport = HttpTransport::new(TransportConfig::default()).expect("transport builds");
        let credential = serde_json::from_value(json!({"bearer": {"credential": "key"}}));
        let auth = DeepSeek::new(&credential.expect("auth decodes"))
            .auth(&Connection {
                base: None,
                credential: Some(&secret),
                model: "deepseek-flash",
                transport: &transport,
                retry: &RetryPolicy::default(),
                betas: AnthropicBetas::default(),
            })
            .expect("bearer authentication is accepted");
        assert_eq!(auth.base_url(), "https://api.deepseek.com");
        let headers = auth.headers().expect("headers build");
        assert_eq!(headers.len(), 1, "only the supplier's own credential");
        assert_eq!(headers["authorization"], "Bearer sk-deepseek");
    }

    /// The storage switch never reaches `DeepSeek`, whether the body is kept as
    /// text or decoded, and every other member does.
    ///
    /// # Panics
    /// Panics when a sent body differs.
    #[test]
    fn the_storage_switch_is_withheld() {
        for body in [
            r#"{"store":false,"model":"dep/m","input":"hi"}"#,
            r#"{"model":"dep/m","store":false,"input":"hi"}"#,
            r#"{"model":"dep/m","input":"hi"}"#,
        ] {
            let kept = RequestJson::parse(body.into()).expect("body parses");
            assert!(kept.text().is_some(), "compact text is kept");
            let decoded = RequestJson::from(serde_json::from_str::<Value>(body).expect("json"));
            for body in [kept, decoded] {
                let withheld =
                    DeepSeek::withheld(GatewayOperation::Responses, &body).expect("accepted");
                let sent = body
                    .to_json_without(Some(withheld), Some("m"))
                    .expect("encodes");
                let sent: Value = serde_json::from_slice(&sent).expect("json");
                assert_eq!(sent, json!({"model": "m", "input": "hi"}));
            }
        }
        // An escaped spelling of the name is never kept as text, so it cannot
        // slip past the byte comparison kept members are found by.
        let escaped = r#"{"\u0073tore":false,"model":"dep/m","input":"hi"}"#;
        let escaped = RequestJson::parse(escaped.into()).expect("body parses");
        assert!(escaped.text().is_none(), "an escaped name is decoded");
        let sent = escaped
            .to_json_without(Some("store"), Some("m"))
            .expect("encodes");
        let sent: Value = serde_json::from_slice(&sent).expect("json");
        assert_eq!(sent, json!({"model": "m", "input": "hi"}));
    }

    /// Requests needing stored state or a provider-run tool are refused under
    /// the member at fault, and a stateless tool turn is not.
    ///
    /// # Panics
    /// Panics when a request is accepted or refused otherwise.
    #[test]
    fn stored_state_and_hosted_tools_are_refused() {
        let call = json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}"});
        let result = json!({"type": "function_call_output", "call_id": "c", "output": "1"});
        let reasoning = json!({"type": "reasoning", "summary": []});
        let user = json!({"role": "user", "content": "hi"});
        let mut spaced = call.clone();
        spaced["namespace"] = json!("n");
        let function = json!({"type": "function", "name": "f"});
        let namespace =
            json!({"type": "namespace", "name": "n", "description": "d", "tools": [function]});
        let cases = [
            (json!({"input": [user, reasoning, call, result]}), None),
            (json!({"tools": [function]}), None),
            (json!({"store": false, "background": false}), None),
            (json!({"store": null, "previous_response_id": null}), None),
            (json!({"store": true}), Some("store")),
            (json!({"store": "no"}), Some("store")),
            (json!({"background": true}), Some("background")),
            (
                json!({"previous_response_id": "r"}),
                Some("previous_response_id"),
            ),
            (json!({"conversation": "c"}), Some("conversation")),
            (json!({"prompt": {"id": "p"}}), Some("prompt")),
            (
                json!({"tools": [function, {"type": "web_search_preview"}]}),
                Some("tools[1]"),
            ),
            (json!({"tools": [namespace]}), Some("tools[0]")),
            (json!({"input": [user, spaced]}), Some("input[1]")),
            (
                json!({"input": [{"type": "input_file", "file_id": "f"}]}),
                Some("input[0]"),
            ),
            (
                json!({"input": [{"type": "item_reference", "id": "i"}]}),
                Some("body"),
            ),
        ];
        for (members, field) in cases {
            let mut body = json!({"model": "deepseek-flash", "input": "hi"});
            for (name, value) in members.as_object().expect("object") {
                body[name] = value.clone();
            }
            let judged = |operation, body: &Value| {
                DeepSeek::withheld(operation, &RequestJson::from(body.clone()))
                    .map_err(|error| error.field)
            };
            let expected = field.map_or(Ok("store"), |field| Err(field.to_owned()));
            assert_eq!(
                judged(GatewayOperation::Responses, &body),
                expected,
                "{members}"
            );
            if members.get("store").is_some() {
                assert_eq!(
                    judged(GatewayOperation::ChatCompletions, &body),
                    expected,
                    "{members}"
                );
            }
        }
    }
}
