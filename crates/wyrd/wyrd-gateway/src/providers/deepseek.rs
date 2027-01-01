//! `DeepSeek`: bearer authentication, its own endpoint and catalog prices, and
//! the `OpenAI` protocols without stored state.

use skald_providers::OpenAiClient;
use skald_providers::auth::OpenAiAuth;
use skald_spec::ProviderName;
use wyrd_spec::gateway::{GatewayOperation, ProviderAuth};

use super::Connection;
use crate::protocols::UnsupportedRequest;
use crate::protocols::openai::responses;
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
    /// instead of being answered without it. Reasoning is replayed as the plain
    /// text `DeepSeek` returns it in; it ignores encrypted content, so reasoning
    /// carrying nothing else is refused too.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming `store` unless it is absent, null
    /// or `false`, and for Responses what [`responses::stateless`] returns, or
    /// `input` when the body still
    /// [needs something stored](responses::needs_stored_beyond_text), reasoning
    /// without its text included.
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
            responses::stateless(body, "DeepSeek")?;
            if responses::needs_stored_beyond_text(body) {
                return Err(UnsupportedRequest::new(
                    "input",
                    "names a response or file stored at the provider, or an item without its content, such as reasoning without reasoning_text; send the content",
                ));
            }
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

    /// The attempt's credential bound to `DeepSeek`'s own endpoint, never the
    /// `OpenAI` default, unless `connection` configures another.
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

    /// Without an override the key goes to `DeepSeek`'s own HTTPS host, which a
    /// loopback receiver cannot show, and never to the `OpenAI` default.
    ///
    /// # Panics
    /// Panics when the destination or the bearer header differs.
    #[test]
    fn production_requests_go_to_deepseek_over_https() {
        assert_public_destination(
            |auth, connection| DeepSeek::new(auth).auth(connection),
            "https://api.deepseek.com",
        );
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

    /// Asserts that a body with each case's members is refused under its field,
    /// or accepted when it has none, on Responses and, for `store`, on Chat.
    ///
    /// # Panics
    /// Panics when a body is judged otherwise.
    fn assert_judged(cases: &[(Value, Option<&str>)]) {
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

    /// Requests needing stored state or a provider-run tool are refused under
    /// the member at fault, and a stateless tool turn is not.
    ///
    /// # Panics
    /// Panics when a request is accepted or refused otherwise.
    #[test]
    fn stored_state_and_hosted_tools_are_refused() {
        let call = json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}"});
        let result = json!({"type": "function_call_output", "call_id": "c", "output": "1"});
        let user = json!({"role": "user", "content": "hi"});
        let mut spaced = call.clone();
        spaced["namespace"] = json!("n");
        let function = json!({"type": "function", "name": "f"});
        let namespace =
            json!({"type": "namespace", "name": "n", "description": "d", "tools": [function]});
        let cases = [
            (json!({"input": [user, call, result]}), None),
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
        assert_judged(&cases);
    }

    /// Something only the provider holds is refused however deep the body names
    /// it, and so is reasoning without the plain text `DeepSeek` reads.
    ///
    /// # Panics
    /// Panics when a request is accepted or refused otherwise.
    #[test]
    fn provider_held_references_are_refused() {
        let user = json!({"role": "user", "content": "hi"});
        let call = json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}"});
        let result = json!({"type": "function_call_output", "call_id": "c", "output": "1"});
        let reasoning = |members: Value| {
            let mut item = json!({"type": "reasoning", "id": "rs_1", "summary": []});
            for (name, value) in members.as_object().expect("object") {
                item[name] = value.clone();
            }
            item
        };
        let thought = |text: &str| json!([{"type": "reasoning_text", "text": text}]);
        let readable = reasoning(json!({"content": thought("because")}));
        let sealed = reasoning(json!({"encrypted_content": "gAAA"}));
        let both = reasoning(json!({"encrypted_content": "gAAA", "content": thought("because")}));
        let summary = json!([{"type": "summary_text", "text": "because"}]);
        let file = json!({"type": "input_file", "file_id": "f"});
        let image = json!({"type": "input_image", "file_id": "f"});
        let read = json!({"type": "function_call_output", "call_id": "c", "output": [file]});
        let cases = [
            (json!({"input": [user, readable, call, result]}), None),
            (json!({"input": [user, both, call, result]}), None),
            (
                json!({"input": [user, sealed, call, result]}),
                Some("input"),
            ),
            (
                json!({"input": [user, reasoning(json!({}))]}),
                Some("input"),
            ),
            (
                json!({"input": [user, reasoning(json!({"summary": summary}))]}),
                Some("input"),
            ),
            (
                json!({"input": [user, reasoning(json!({"encrypted_content": " "}))]}),
                Some("input"),
            ),
            (
                json!({"input": [user, reasoning(json!({"content": thought(" ")}))]}),
                Some("input"),
            ),
            (
                json!({"input": [{"role": "user", "content": [file]}]}),
                Some("input"),
            ),
            (
                json!({"input": [{"role": "user", "content": [image]}]}),
                Some("body"),
            ),
            (json!({"input": [user, call, read]}), Some("input")),
            (
                json!({"prompt_cache_options": {"comparison_response_id": "r"}}),
                Some("input"),
            ),
            (
                json!({"prompt_cache_options": {"comparison_response_id": null}}),
                None,
            ),
            (
                json!({"tools": [{"type": "file_search", "vector_store_ids": ["v"]}]}),
                Some("tools[0]"),
            ),
        ];
        assert_judged(&cases);
    }
}
