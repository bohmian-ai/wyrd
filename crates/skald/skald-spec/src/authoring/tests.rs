//! Authored Prompt compilation: portable and native forms compile to the
//! request, model, variables, and response type they describe, round-trip
//! as authored, and refuse invalid fields at their authored path.

use serde_json::{Value, json};

use crate::authoring::AuthoredPrompt;
use crate::{ProviderName, ProviderRequest, ResponseType, SkaldError, SkaldResult};

/// Decodes and compiles one authored spec body; decode failures report
/// the field `decode`.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] with field `decode` when the body
/// is not an [`AuthoredPrompt`], and the compiler's own refusal otherwise.
fn compile(body: Value) -> SkaldResult<crate::Prompt> {
    serde_json::from_value::<AuthoredPrompt>(body)
        .map_err(|error| SkaldError::PromptInvalid {
            field: "decode".to_owned(),
            message: error.to_string(),
        })?
        .compile()
}

/// Returns the refused field of an authored body that must not compile.
///
/// # Panics
///
/// Panics when the body compiles or fails with anything other than a
/// field refusal.
fn refused(body: Value) -> String {
    match compile(body) {
        Err(SkaldError::PromptInvalid { field, .. }) => field,
        other => panic!("expected a field refusal, got {other:?}"),
    }
}

/// A Google `decisions` Prompt compiles to the native Decisions request
/// with its model in the body, discovers its input placeholder, reads
/// back unchanged, and is refused on every provider but Google.
#[test]
fn native_decisions_prompt_compiles_for_google_only() {
    let authored = json!({"provider": "google", "model": "gemini-decision-1",
        "format": "decisions",
        "body": {"input": "${context}", "questions": {
            "billing": {"type": "noul", "instructions": "Is it billing?",
                        "criteria": {"true_description": "a charge",
                                     "false_description": "not one"}}}}});
    let prompt = compile(authored.clone()).expect("compiles");
    assert!(matches!(
        prompt.request,
        ProviderRequest::GeminiDecisions(_)
    ));
    assert_eq!(body(&prompt)["model"], json!("gemini-decision-1"));
    assert_eq!(prompt.variables, ["context"]);
    assert!(prompt.yields_structured_output());
    assert_eq!(serde_json::to_value(&prompt).expect("json"), authored);
    for provider in ["vertex", "jev", "openai", "anthropic"] {
        let mut other = authored.clone();
        other["provider"] = json!(provider);
        assert_eq!(refused(other), "format", "{provider} refuses decisions");
    }
    let mut jev_criteria = authored;
    jev_criteria["body"]["questions"]["billing"]["criteria"] =
        json!({"true": "a charge", "false": "not one"});
    assert_eq!(
        refused(jev_criteria),
        "body",
        "Jev criteria are not Google's"
    );
}

/// Returns the provider-native body of a compiled Prompt.
///
/// # Panics
///
/// Panics when the request cannot be serialized.
fn body(prompt: &crate::Prompt) -> Value {
    serde_json::to_value(&prompt.request).expect("request json")["body"].clone()
}

/// The schema the portable content prompts are answered under.
fn answer_schema() -> Value {
    json!({"type": "object", "properties": {"answer": {"type": "string"}}, "required": ["answer"]})
}

/// An inline PDF source.
fn inline_pdf() -> Value {
    json!({"type": "base64", "mime_type": "application/pdf", "data": "JVBERi0="})
}

/// A portable prompt for `provider` with text, an image binding, and
/// `document`, in two turns with settings and a response schema.
fn portable_content(provider: &str, document: &Value) -> Value {
    json!({
        "provider": provider,
        "model": "org/model-1",
        "system": "Be brief.",
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "Compare {{question}}"},
                {"type": "image", "source": "${media:photo}"},
                {"type": "document", "source": document},
            ]},
            {"role": "assistant", "content": "ok"},
        ],
        "settings": {"temperature": 0.2, "top_p": 0.9, "max_output_tokens": 64, "stop_sequences": ["END"]},
        "response_format": answer_schema(),
    })
}

/// Proves portable text, image, and document blocks compile in order for
/// OpenAI, structured output takes the deterministic schema
/// name, and media bindings and slash-containing models are kept.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn portable_content_and_schema() {
    let openai =
        compile(portable_content("openai", &inline_pdf())).expect("openai portable compiles");
    assert_eq!(openai.model, "org/model-1", "a slash model is preserved");
    assert_eq!(openai.variables, vec!["question"]);
    assert_eq!(openai.media_variables, vec!["photo"]);
    assert_eq!(
        openai.response_type,
        ResponseType::JsonSchema {
            name: "response".to_owned(),
            schema: answer_schema().into()
        }
    );
    assert!(matches!(
        openai.request,
        ProviderRequest::OpenAiChatCompletion(_)
    ));
    let chat = body(&openai);
    assert_eq!(
        chat["messages"][0],
        json!({"role": "system", "content": "Be brief."})
    );
    let parts = chat["messages"][1]["content"].as_array().expect("parts");
    assert_eq!(
        parts[0],
        json!({"type": "text", "text": "Compare {{question}}"})
    );
    assert_eq!(parts[1], json!({"type": "text", "text": "${media:photo}"}));
    assert_eq!(
        parts[2]["type"], "file",
        "the literal document is bound in place"
    );
    assert_eq!(
        chat["messages"][2],
        json!({"role": "assistant", "content": "ok"})
    );
    assert_eq!(chat["max_completion_tokens"], 64);
    assert_eq!(chat["stop"], json!(["END"]));
    assert_eq!(chat["response_format"]["json_schema"]["name"], "response");
    assert_eq!(chat["response_format"]["json_schema"]["strict"], true);
}

/// Proves the same portable prompt compiles for Anthropic, Google and
/// Vertex, whose own source rules apply to literal media.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn portable_content_reaches_every_other_provider() {
    let claude =
        body(&compile(portable_content("anthropic", &inline_pdf())).expect("anthropic compiles"));
    assert_eq!(claude["system"], "Be brief.");
    assert_eq!(claude["max_tokens"], 64);
    assert_eq!(claude["stop_sequences"], json!(["END"]));
    assert_eq!(claude["output_config"]["format"]["schema"], answer_schema());
    assert_eq!(claude["messages"][1]["role"], "assistant");
    let blocks = claude["messages"][0]["content"].as_array().expect("blocks");
    assert_eq!(
        blocks.len(),
        3,
        "text, binding, and literal document stay in order"
    );
    assert_eq!(blocks[2]["type"], "document");

    let gemini =
        body(&compile(portable_content("google", &inline_pdf())).expect("google compiles"));
    assert_eq!(
        gemini["system_instruction"]["parts"][0]["text"],
        "Be brief."
    );
    assert_eq!(gemini["contents"][1]["role"], "model");
    assert_eq!(gemini["generation_config"]["max_output_tokens"], 64);
    assert_eq!(
        gemini["generation_config"]["response_mime_type"],
        "application/json"
    );
    assert_eq!(
        gemini["generation_config"]["response_json_schema"],
        answer_schema()
    );
    let vertex = compile(portable_content("vertex", &inline_pdf())).expect("vertex compiles");
    assert_eq!(vertex.provider(), ProviderName::Vertex);

    // Existing per-provider source rules apply to literal media.
    let url = json!({"type": "url", "url": "https://example.com/a.pdf"});
    assert!(
        compile(portable_content("google", &url)).is_err(),
        "google refuses a plain url document"
    );
}

/// Proves the nine portable settings map or refuse per the table: a setting
/// outside the destination is refused, never dropped.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn portable_settings_map_or_refuse() {
    let with = |provider: &str, settings: Value| json!({"provider": provider, "model": "m", "messages": [{"role": "user", "content": "hi"}], "settings": settings});
    assert_eq!(
        refused(with("openai", json!({"top_k": 3}))),
        "settings.top_k"
    );
    assert_eq!(
        refused(with(
            "anthropic",
            json!({"max_output_tokens": 8, "seed": 1})
        )),
        "settings.seed"
    );
    assert_eq!(
        refused(with("anthropic", json!({"temperature": 0.1}))),
        "settings.max_output_tokens"
    );
    assert_eq!(
        refused(with("openai", json!({"temperature": 2.5}))),
        "settings.temperature"
    );
    assert_eq!(
        refused(with("openai", json!({"top_p": 1.5}))),
        "settings.top_p"
    );
    assert_eq!(
        refused(with("google", json!({"seed": 4_294_967_296_i64}))),
        "settings.seed"
    );
    assert_eq!(
        refused(with("openai", json!({"stop_sequences": []}))),
        "settings.stop_sequences"
    );
    assert_eq!(refused(with("openai", json!({"temp": 1.0}))), "decode");
    let effort = |provider: &str| {
        with(
            provider,
            json!({"max_output_tokens": 8, "reasoning_effort": "none"}),
        )
    };
    assert_eq!(
        body(&compile(effort("openai")).expect("openai carries reasoning effort"))["reasoning_effort"],
        "none"
    );
    assert_eq!(refused(effort("anthropic")), "settings.reasoning_effort");
    assert_eq!(refused(effort("google")), "settings.reasoning_effort");
    let all = json!({"temperature": 1.0, "top_p": 0.5, "max_output_tokens": 9, "top_k": 4,
                     "stop_sequences": ["x"], "seed": 7, "presence_penalty": 0.5, "frequency_penalty": -0.5});
    let config =
        body(&compile(with("google", all)).expect("google carries all eight"))["generation_config"]
            .clone();
    for field in [
        "temperature",
        "top_p",
        "max_output_tokens",
        "top_k",
        "stop_sequences",
        "seed",
        "presence_penalty",
        "frequency_penalty",
    ] {
        assert!(
            !config[field].is_null(),
            "{field} maps to generation config"
        );
    }
}

/// Proves portable prompts of an invalid shape are refused by member.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn portable_shapes_are_checked() {
    let plain = |extra: Value| {
        let mut authored = json!({"provider": "openai", "model": "m", "messages": [{"role": "user", "content": "hi"}]});
        if let (Some(authored), Value::Object(extra)) = (authored.as_object_mut(), extra) {
            authored.extend(extra);
        }
        authored
    };
    assert_eq!(refused(plain(json!({"model": " "}))), "model");
    assert_eq!(
        refused(plain(
            json!({"messages": [{"role": "user", "content": ""}]})
        )),
        "messages"
    );
    assert_eq!(refused(plain(json!({"provider": "jev"}))), "format");
    assert_eq!(
        refused(plain(
            json!({"messages": [{"role": "user", "content": [{"type": "image", "source": "see ${media:x}"}]}]})
        )),
        "messages.content.source"
    );
    assert_eq!(
        refused(plain(
            json!({"messages": [{"role": "assistant", "content": [{"type": "image", "source": "${media:x}"}]}]})
        )),
        "messages.content"
    );
    assert_eq!(
        refused(plain(
            json!({"messages": [{"role": "system", "content": "x"}]})
        )),
        "decode"
    );
    assert_eq!(refused(plain(json!({"variables": ["x"]}))), "decode");
}

/// Proves the model is literal configuration in both forms: placeholder
/// grammars and control characters are refused before variable
/// derivation, so rendering can never rewrite the target, while content
/// variables still render and a slash model stays exact. Direct native
/// construction refuses a Chat, Responses, Anthropic, or Jev body whose
/// model is templated or differs from the canonical model, accepts a
/// matching slash model, and keeps model-less GenerateContent.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn model_is_literal_configuration() {
    let portable = |model: &str| json!({"provider": "openai", "model": model, "messages": [{"role": "user", "content": "{{question}}"}]});
    let native = |model: &str| {
        json!({"provider": "anthropic", "model": model, "format": "messages",
                                      "body": {"max_tokens": 8, "messages": [{"role": "user", "content": [{"type": "text", "text": "{{question}}"}]}]}})
    };
    for model in [
        "{{target}}",
        "${target}",
        "org/{{target}}",
        "${media:x}",
        "gpt\n4o",
        "gpt\u{0}",
    ] {
        assert_eq!(refused(portable(model)), "model", "portable {model:?}");
        assert_eq!(refused(native(model)), "model", "native {model:?}");
    }
    assert!(matches!(
        crate::Prompt::new(crate::ProviderRequest::OpenAiChatCompletion(crate::common::openai_chat_request()), "${target}"),
        Err(SkaldError::PromptInvalid { field, .. }) if field == "model"
    ));

    let with_model = |model: &str| {
        let mut chat = crate::common::openai_chat_request();
        chat.model = model.to_owned();
        let mut responses = crate::common::openai_responses_request();
        responses.model = model.to_owned();
        let mut anthropic = crate::common::anthropic_request();
        anthropic.model = model.to_owned();
        let mut jev = crate::common::jev_request();
        jev.model = model.to_owned();
        [
            ProviderRequest::OpenAiChatCompletion(chat),
            ProviderRequest::OpenAiResponses(responses),
            ProviderRequest::AnthropicMessage(anthropic),
            ProviderRequest::JevSystemOne(jev),
        ]
    };
    for body_model in ["{{target}}", "${target}", "other-model"] {
        for request in with_model(body_model) {
            assert!(
                matches!(
                    crate::Prompt::new(request.clone(), "org/model-1"),
                    Err(SkaldError::PromptInvalid { ref field, .. }) if field == "body.model"
                ),
                "{body_model:?} body model in {request:?}"
            );
        }
    }
    for request in with_model("org/model-1") {
        let prompt = crate::Prompt::new(request, "org/model-1").expect("a matching body model");
        assert!(!prompt.variables.contains(&"target".to_owned()));
    }
    crate::Prompt::new(
        ProviderRequest::GeminiGenerateContent(crate::common::google_request()),
        "gemini-2.5-pro",
    )
    .expect("model-less GenerateContent keeps its canonical model");

    for body in [portable("org/model-1"), native("org/model-1")] {
        let prompt = compile(body).expect("a slash literal compiles");
        assert_eq!(prompt.variables, vec!["question"]);
        let rendered = prompt
            .render(&[("question", "why?"), ("target", "evil")])
            .expect("content variables render");
        let rendered = serde_json::to_value(&rendered).expect("request json");
        assert_eq!(rendered["body"]["model"], "org/model-1");
    }
}

/// A portable prompt for `provider` answered under `schema`.
fn portable_schema(provider: &str, schema: &Value) -> Value {
    json!({"provider": provider, "model": "m", "messages": [{"role": "user", "content": "hi"}],
           "settings": {"max_output_tokens": 8}, "response_format": schema})
}

/// An object schema of `properties`.
fn object(properties: Value) -> Value {
    json!({"type": "object", "properties": properties})
}

/// Proves output schemas are validated before compilation in both forms:
/// invalid type names, non-string `required`, and non-object
/// `properties` are refused at their exact field, at any depth; malformed
/// numeric, string, reference, conditional, dependent, and `$defs`
/// keywords fail standard meta-validation in the portable and native
/// forms, a declared draft is validated by its own rules, and a custom
/// `$schema` is refused without fetching it; strict OpenAI output refuses a non-object root that Anthropic,
/// GenerateContent, and non-strict native OpenAI accept; and valid nested
/// schemas, references, type unions, and native options keep their
/// authored bytes.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn output_schemas_are_validated() {
    for (schema, field) in [
        (
            object(json!({"a": {"type": "not-a-json-schema-type"}})),
            "response_format.properties.a.type",
        ),
        (
            object(json!({"a": {"type": ["string", 3]}})),
            "response_format.properties.a.type",
        ),
        (
            json!({"type": "object", "required": "a"}),
            "response_format.required",
        ),
        (
            json!({"type": "object", "required": ["a", 1]}),
            "response_format.required.1",
        ),
        (
            json!({"type": "object", "properties": []}),
            "response_format.properties",
        ),
        (
            object(json!({"a": {"type": "array", "items": 3}})),
            "response_format.properties.a.items",
        ),
        (
            object(json!({"a": {"anyOf": {"type": "string"}}})),
            "response_format.properties.a.anyOf",
        ),
    ] {
        for provider in ["openai", "anthropic", "google"] {
            assert_eq!(
                refused(portable_schema(provider, &schema)),
                field,
                "{provider} {schema}"
            );
        }
    }
}

/// Proves malformed keywords of any draft are refused by path in the
/// portable and native forms, and valid schemas of each draft are kept.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn output_schemas_follow_their_draft() {
    let anthropic_native = |schema: Value| {
        json!({"provider": "anthropic", "model": "claude", "format": "messages",
        "body": {"max_tokens": 8, "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
                 "output_config": {"format": {"type": "json_schema", "schema": schema}}}})
    };
    for (schema, path) in [
        (
            object(json!({"n": {"type": "number", "minimum": "wrong"}})),
            "properties.n.minimum",
        ),
        (object(json!({"r": {"$ref": 5}})), "properties.r.$ref"),
        (
            object(json!({"s": {"type": "string", "minLength": -1}})),
            "properties.s.minLength",
        ),
        (
            object(json!({"l": {"type": "array", "uniqueItems": "yes"}})),
            "properties.l.uniqueItems",
        ),
        (
            json!({"type": "object", "if": {"properties": {"a": {"const": 1}}}, "then": {"required": "a"}}),
            "then.required",
        ),
        (
            json!({"type": "object", "dependentSchemas": {"a": {"maxProperties": -2}}}),
            "dependentSchemas.a.maxProperties",
        ),
        (
            json!({"type": "object", "$defs": {"item": {"type": "object", "properties": {"x": {"maxItems": "many"}}}}}),
            "$defs.item.properties.x.maxItems",
        ),
        (
            json!({"$schema": "http://json-schema.org/draft-04/schema#", "type": "object",
                   "properties": {"n": {"type": "number", "exclusiveMinimum": 5}}}),
            "properties.n.exclusiveMinimum",
        ),
        (
            json!({"$schema": "https://example.com/custom-meta", "type": "object"}),
            "$schema",
        ),
    ] {
        for provider in ["openai", "anthropic", "google"] {
            assert_eq!(
                refused(portable_schema(provider, &schema)),
                format!("response_format.{path}"),
                "{provider} {schema}"
            );
        }
        assert_eq!(
            refused(anthropic_native(schema.clone())),
            format!("body.output_config.format.schema.{path}"),
            "native {schema}"
        );
    }
    for schema in [
        json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
               "properties": {"n": {"type": "number", "exclusiveMinimum": 5}},
               "if": {"properties": {"n": {"const": 6}}}, "then": {"required": ["n"]},
               "dependentSchemas": {"n": {"maxProperties": 2}}}),
        json!({"$schema": "http://json-schema.org/draft-07/schema#", "type": "object",
               "properties": {"item": {"$ref": "#/definitions/item"}},
               "definitions": {"item": {"type": "string", "minLength": 1}}}),
        object(json!({"n": {"type": "number", "exclusiveMinimum": 5}})),
    ] {
        for provider in ["openai", "anthropic", "google"] {
            let compiled = compile(portable_schema(provider, &schema))
                .unwrap_or_else(|error| panic!("{provider} {schema}: {error}"));
            assert!(
                matches!(&compiled.response_type, ResponseType::JsonSchema { schema: kept, .. } if *kept == schema),
                "{provider} keeps the authored schema"
            );
        }
        compile(anthropic_native(schema.clone())).expect("valid native schema compiles");
    }
}

/// Proves valid schemas and native options keep their authored bytes, and
/// only strict OpenAI output refuses a root that is not an object.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn output_schemas_keep_their_authored_bytes() {
    let nested = json!({
        "type": "object",
        "properties": {
            "items": {"type": "array", "items": {"$ref": "#/$defs/item"}},
            "note": {"type": ["string", "null"], "description": "free text"},
        },
        "required": ["items", "note"],
        "additionalProperties": false,
        "$defs": {"item": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}},
    });
    for (provider, path) in [
        ("openai", "/response_format/json_schema/schema"),
        ("anthropic", "/output_config/format/schema"),
        ("google", "/generation_config/response_json_schema"),
    ] {
        let compiled =
            body(&compile(portable_schema(provider, &nested)).expect("nested schema compiles"));
        assert_eq!(
            compiled.pointer(path),
            Some(&nested),
            "{provider} keeps the schema bytes"
        );
    }

    let list = json!({"type": "array", "items": {"type": "string"}});
    assert_eq!(
        refused(portable_schema("openai", &list)),
        "response_format.type",
        "strict chat_completion output needs an object root"
    );
    for provider in ["anthropic", "google"] {
        compile(portable_schema(provider, &list)).expect("a list root compiles off OpenAI");
    }
    let inline = object(json!({"ids": {"type": "array", "items": {"type": "integer"}}}));

    let native = |format: Value| {
        json!({"provider": "openai", "model": "gpt-4o", "format": "chat_completion",
        "body": {"messages": [{"role": "user", "content": "hi"}], "x_custom": 1,
                 "response_format": {"type": "json_schema", "json_schema": {"name": "answer", "strict": false, "schema": format}}}})
    };
    assert_eq!(
        refused(native(object(json!({"a": {"type": "text"}})))),
        "body.response_format.json_schema.schema.properties.a.type"
    );
    let prompt = compile(native(inline.clone())).expect("valid native schema compiles");
    assert_eq!(
        body(&prompt)["response_format"]["json_schema"]["name"],
        "answer"
    );
    assert_eq!(
        body(&prompt)["response_format"]["json_schema"]["strict"],
        false
    );
    assert_eq!(body(&prompt)["x_custom"], 1);
    compile(native(list)).expect("non-strict native output accepts a list root");
    assert_eq!(
        refused(
            json!({"provider": "vertex", "model": "gemini", "format": "generate_content",
            "body": {"contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                     "generation_config": {"response_schema": object(json!({"a": {"required": [1]}}))}}})
        ),
        "body.generation_config.response_schema.properties.a.required.0"
    );
}

/// Proves a portable binding keeps its block's media kind: binding the
/// other kind is refused in both directions before the request changes,
/// one name declared as both kinds is refused, matching bindings keep
/// their order, and native untyped placeholders accept either kind.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn portable_media_bindings_keep_their_kind() {
    use crate::MediaRef;

    let authored = |provider: &str, blocks: Value| {
        json!({"provider": provider, "model": "m",
        "settings": {"max_output_tokens": 8}, "messages": [{"role": "user", "content": blocks}]})
    };
    let image = MediaRef::image_base64("image/png", "iVBORw0KGgo=");
    let document = MediaRef::document_base64("application/pdf", "JVBERi0=");
    for provider in ["openai", "anthropic", "google"] {
        let blocks = json!([
            {"type": "image", "source": "${media:photo}"},
            {"type": "text", "text": "and"},
            {"type": "document", "source": "${media:report}"},
            {"type": "image", "source": "${media:photo}"},
        ]);
        let mut prompt = compile(authored(provider, blocks)).expect("portable media compiles");
        let before = prompt.request.clone();
        for (name, media) in [("photo", &document), ("report", &image)] {
            assert!(
                matches!(
                    prompt.bind_media_mut(name, media),
                    Err(SkaldError::InvalidMediaType(_))
                ),
                "{provider}: {name} refuses the other kind"
            );
            assert_eq!(
                prompt.request, before,
                "{provider}: refusal leaves the request untouched"
            );
        }
        prompt
            .bind_media_mut("photo", &image)
            .expect("matching image binds");
        prompt
            .bind_media_mut("report", &document)
            .expect("matching document binds");
        let text = serde_json::to_string(&prompt.request).expect("request json");
        let (first, report, last) = (
            text.find("iVBORw0KGgo=").expect("image bound"),
            text.find("JVBERi0=").expect("document bound"),
            text.rfind("iVBORw0KGgo=").expect("image bound twice"),
        );
        assert!(
            first < report && report < last,
            "{provider}: order is retained"
        );

        let conflict = json!([
            {"type": "image", "source": "${media:x}"},
            {"type": "document", "source": "${media:x}"},
        ]);
        assert_eq!(
            refused(authored(provider, conflict)),
            "messages.content.source",
            "{provider}: one name cannot be both kinds"
        );
    }

    let mut native = compile(
        json!({"provider": "openai", "model": "m", "format": "chat_completion",
        "body": {"messages": [{"role": "user", "content": "see ${media:x}"}]}}),
    )
    .expect("native compiles");
    native
        .clone()
        .bind_media_mut("x", &image)
        .expect("untyped binds an image");
    native
        .bind_media_mut("x", &document)
        .expect("untyped binds a document");
}

/// Proves a literal media source never takes an authored media name, even
/// one spelled like the compiler's own: authored `__wyrd_media_*` bindings
/// before and after a literal, repeated in a later turn, or written as a
/// token in message text stay required, keep their declared kind, and
/// bind the caller's source in place, while every literal keeps its
/// position. A same-named `${name}` text variable stays a text variable,
/// and the Prompt still serializes exactly as authored.
///
/// # Panics
///
/// Panics when any compile, refusal, render, or order assertion fails.
#[test]
fn portable_literals_never_alias_authored_media() {
    use crate::MediaRef;

    let fixed = json!({"type": "base64", "mime_type": "image/png", "data": "RklYRUQ="});
    let later = json!({"type": "base64", "mime_type": "image/png", "data": "TEFURVI="});
    let caller = MediaRef::image_base64("image/png", "Q0FMTEVS");
    let report = MediaRef::document_base64("application/pdf", "JVBERi0=");
    let sorted = |prompt: &crate::Prompt| {
        let mut names = prompt.media_variables.clone();
        names.sort();
        names
    };
    for provider in ["openai", "anthropic", "google"] {
        let authored = json!({"provider": provider, "model": "m",
        "settings": {"max_output_tokens": 8},
        "messages": [
            {"role": "user", "content": [
                {"type": "image", "source": fixed},
                {"type": "image", "source": "${media:__wyrd_media_0}"},
                {"type": "text", "text": "and"},
            ]},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": [
                {"type": "text", "text": "again ${media:__wyrd_media_1}"},
                {"type": "image", "source": "${media:__wyrd_media_0}"},
                {"type": "image", "source": later},
            ]},
        ]});
        let mut prompt = compile(authored.clone()).expect("mixed media compiles");
        assert_eq!(
            serde_json::to_value(&prompt).expect("authored json"),
            authored,
            "{provider}: serializes as authored"
        );
        assert_eq!(
            sorted(&prompt),
            ["__wyrd_media_0", "__wyrd_media_1"],
            "{provider}: authored media names stay required"
        );
        assert!(
            matches!(
                prompt.render(&[]),
                Err(SkaldError::MissingMediaVariable { .. })
            ),
            "{provider}: render needs the caller's media"
        );
        assert!(
            matches!(
                prompt.bind_media("__wyrd_media_0", &report),
                Err(SkaldError::InvalidMediaType(_))
            ),
            "{provider}: the authored image binding refuses a document"
        );
        prompt
            .bind_media_mut("__wyrd_media_0", &caller)
            .expect("caller image binds");
        prompt
            .bind_media_mut("__wyrd_media_1", &report)
            .expect("text token binds");
        let text =
            serde_json::to_string(&prompt.render(&[]).expect("renders")).expect("request json");
        let at = |needle: &str| text.find(needle).expect(needle);
        assert!(
            at("RklYRUQ=") < at("Q0FMTEVS")
                && at("Q0FMTEVS") < at("JVBERi0=")
                && at("JVBERi0=") < text.rfind("Q0FMTEVS").expect("caller twice")
                && text.rfind("Q0FMTEVS").expect("caller twice") < at("TEFURVI="),
            "{provider}: fixed, caller, report, caller, later in order: {text}"
        );
    }
}

/// Proves a document binding and a text variable spelled like the
/// compiler's own names keep their kind beside an image literal.
///
/// # Panics
///
/// Panics when any compile, refusal, or render assertion fails.
#[test]
fn portable_literals_keep_other_names_apart() {
    use crate::MediaRef;

    let fixed = json!({"type": "base64", "mime_type": "image/png", "data": "RklYRUQ="});
    let caller = MediaRef::image_base64("image/png", "Q0FMTEVS");
    let report = MediaRef::document_base64("application/pdf", "JVBERi0=");
    for provider in ["openai", "anthropic", "google"] {
        let document = compile(json!({"provider": provider, "model": "m",
        "settings": {"max_output_tokens": 8},
        "messages": [{"role": "user", "content": [
            {"type": "document", "source": "${media:__wyrd_media_0}"},
            {"type": "image", "source": fixed},
        ]}]}))
        .expect("document binding beside an image literal compiles");
        assert_eq!(
            document.media_variables,
            ["__wyrd_media_0"],
            "{provider}: the document binding stays required"
        );
        assert!(
            matches!(
                document.bind_media("__wyrd_media_0", &caller),
                Err(SkaldError::InvalidMediaType(_))
            ),
            "{provider}: the document binding refuses an image"
        );
        document
            .bind_media("__wyrd_media_0", &report)
            .expect("document binds");

        let variable = compile(json!({"provider": provider, "model": "m",
        "settings": {"max_output_tokens": 8},
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "say ${__wyrd_media_0}"},
            {"type": "image", "source": fixed},
        ]}]}))
        .expect("text variable beside a literal compiles");
        assert_eq!(variable.variables, ["__wyrd_media_0"], "{provider}");
        assert!(variable.media_variables.is_empty(), "{provider}");
        let text = serde_json::to_string(
            &variable
                .render(&[("__wyrd_media_0", "hello")])
                .expect("renders"),
        )
        .expect("request json");
        assert!(
            text.contains("say hello") && text.contains("RklYRUQ="),
            "{provider}: text variable and literal both land: {text}"
        );
    }
}

/// A portable prompt for `provider` holding one `kind` block of `source`.
fn media_prompt(provider: &str, kind: &str, source: &Value) -> Value {
    json!({"provider": provider, "model": "m",
    "settings": {"max_output_tokens": 8},
    "messages": [{"role": "user", "content": [{"type": kind, "source": source}]}]})
}

/// An inline media source.
fn inline(mime: &str, data: &str) -> Value {
    json!({"type": "base64", "mime_type": mime, "data": data})
}

/// A file media source.
fn file(uri: &str, mime: &str) -> Value {
    json!({"type": "file", "uri": uri, "mime_type": mime})
}

/// Proves literal and bound media sources are validated before the
/// request changes: malformed or over-budget base64, MIME types that do
/// not match the kind or the provider, and unsupported Google file URIs
/// are refused, while supported sources and provider file ids bind as
/// written.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn media_sources_are_validated() {
    use base64::Engine;

    let media_error = |result: SkaldResult<crate::Prompt>| match result {
        Err(
            error @ (SkaldError::InvalidMediaType(_)
            | SkaldError::MediaTooLarge { .. }
            | SkaldError::UnsupportedMediaForProvider { .. }),
        ) => error.code(),
        other => panic!("expected a media refusal, got {other:?}"),
    };
    let oversized = base64::engine::general_purpose::STANDARD.encode(vec![
        0_u8;
        usize::try_from(
            crate::media::MAX_MEDIA_FILE_BYTES
        )
        .expect("budget fits")
            + 1
    ]);
    for provider in ["openai", "anthropic", "google"] {
        for (kind, source, code) in [
            (
                "image",
                inline("image/png", "%%%"),
                "SKALD_SPEC_400_INVALID_MEDIA_TYPE",
            ),
            (
                "image",
                inline("application/pdf", "JVBERi0="),
                "SKALD_SPEC_400_INVALID_MEDIA_TYPE",
            ),
            (
                "document",
                inline("image/png", "iVBORw0KGgo="),
                "SKALD_SPEC_400_INVALID_MEDIA_TYPE",
            ),
            (
                "document",
                inline(" ", "JVBERi0="),
                "SKALD_SPEC_400_INVALID_MEDIA_TYPE",
            ),
            (
                "document",
                inline("pdf", "JVBERi0="),
                "SKALD_SPEC_400_INVALID_MEDIA_TYPE",
            ),
            (
                "document",
                inline("application/pdf", &oversized),
                "SKALD_SPEC_400_MEDIA_TOO_LARGE",
            ),
        ] {
            assert_eq!(
                media_error(compile(media_prompt(provider, kind, &source))),
                code,
                "{provider} {kind} {source:.80}"
            );
        }
    }
    for (provider, kind, source) in [
        ("openai", "image", inline("image/bmp", "QUJD")),
        ("anthropic", "image", inline("image/svg+xml", "QUJD")),
        ("anthropic", "document", inline("text/plain", "QUJD")),
        (
            "google",
            "document",
            file("https://example.com/a.pdf", "application/pdf"),
        ),
    ] {
        assert!(
            media_error(compile(media_prompt(provider, kind, &source)))
                .starts_with("SKALD_SPEC_400"),
            "{provider} refuses {kind} {source}"
        );
    }
}

/// Proves supported media compiles as written, and a refused binding leaves
/// the request untouched.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn supported_media_binds_as_written() {
    use crate::{MediaRef, MediaSource};

    for (provider, kind, source, needle) in [
        ("google", "image", inline("image/heic", "QUJD"), "QUJD"),
        ("google", "document", inline("text/plain", "QUJD"), "QUJD"),
        (
            "openai",
            "document",
            inline("application/pdf", "JVBERi0="),
            "JVBERi0=",
        ),
        (
            "google",
            "document",
            file("gs://bucket/a.pdf", "application/pdf"),
            "gs://bucket/a.pdf",
        ),
        (
            "google",
            "document",
            file(
                "https://generativelanguage.googleapis.com/v1beta/files/abc",
                "application/pdf",
            ),
            "v1beta/files/abc",
        ),
        (
            "openai",
            "document",
            json!({"type": "file", "uri": "file-abc123"}),
            "file-abc123",
        ),
        (
            "anthropic",
            "image",
            json!({"type": "file", "uri": "file_011CN"}),
            "file_011CN",
        ),
    ] {
        let prompt =
            compile(media_prompt(provider, kind, &source)).expect("supported media compiles");
        assert!(
            body(&prompt).to_string().contains(needle),
            "{provider} keeps {needle}"
        );
    }

    let mut bound = compile(media_prompt("anthropic", "image", &json!("${media:photo}")))
        .expect("binding compiles");
    let before = bound.request.clone();
    let bad = MediaRef {
        kind: crate::MediaKind::Image,
        source: MediaSource::Base64 {
            mime_type: "image/png".to_owned(),
            data: "not base64!".to_owned(),
        },
    };
    assert!(matches!(
        bound.bind_media_mut("photo", &bad),
        Err(SkaldError::InvalidMediaType(_))
    ));
    assert_eq!(
        bound.request, before,
        "a refused source leaves the request untouched"
    );
}

/// Proves the native form: model inserted at compile and refused in the
/// body, provider/format pairs validated, portable fields refused beside a
/// body, unknown native options preserved, and the authored form
/// round-tripping through the runtime Prompt unchanged.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn native_body_pairs_and_round_trip() {
    let native = json!({
        "provider": "openai",
        "model": "gpt-4o",
        "format": "chat_completion",
        "body": {"messages": [{"role": "user", "content": "{{question}}"}], "temperature": 0.2, "x_custom": 1},
    });
    let prompt = compile(native.clone()).expect("native compiles");
    assert_eq!(body(&prompt)["model"], "gpt-4o");
    assert_eq!(
        body(&prompt)["x_custom"],
        1,
        "unknown native options survive"
    );
    assert_eq!(prompt.variables, vec!["question"]);
    assert_eq!(serde_json::to_value(&prompt).expect("prompt json"), native);

    let with = |extra: Value| {
        let mut authored = native.clone();
        if let (Some(authored), Value::Object(extra)) = (authored.as_object_mut(), extra) {
            authored.extend(extra);
        }
        authored
    };
    assert_eq!(
        refused(with(json!({"body": {"model": "gpt-4o", "messages": []}}))),
        "body.model"
    );
    assert_eq!(refused(with(json!({"format": "messages"}))), "format");
    assert_eq!(
        refused(with(json!({"format": "open_ai_chat_completion"}))),
        "decode"
    );
    assert_eq!(refused(with(json!({"system": "x"}))), "system");
    assert_eq!(refused(with(json!({"format": null}))), "format");
    assert_eq!(
        refused(json!({"provider": "anthropic", "model": "m", "format": "messages"})),
        "body"
    );
    let google = compile(json!({
        "provider": "vertex", "model": "gemini-2.5-flash", "format": "generate_content",
        "body": {"contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
    }))
    .expect("vertex native compiles");
    assert!(
        body(&google).get("model").is_none(),
        "generate_content carries model in the URL"
    );
    assert_eq!(google.provider(), ProviderName::Vertex);

    let portable = json!({"provider": "anthropic", "model": "claude", "messages": [{"role": "user", "content": "hi"}],
                          "settings": {"max_output_tokens": 5}});
    let prompt = compile(portable.clone()).expect("portable compiles");
    assert_eq!(
        serde_json::to_value(&prompt).expect("prompt json"),
        portable
    );

    let mut rerouted = prompt.clone();
    rerouted.provider = None;
    assert_eq!(
        serde_json::to_value(&rerouted).expect("rerouted prompt json")["format"],
        "messages",
        "a Prompt whose provider changed serializes natively"
    );

    let mut edited = prompt;
    edited.model = "claude-next".to_owned();
    let authored = serde_json::to_value(&edited).expect("edited prompt json");
    assert_eq!(
        authored["format"], "messages",
        "a mutated Prompt serializes natively"
    );
    assert_eq!(authored["model"], "claude-next");
}

/// Proves a native GenerateContent body may omit `role`, as Gemini's own
/// API allows, on its `system_instruction` and on a turn, and that the
/// absent role round-trips as absent rather than as an empty string.
///
/// # Panics
///
/// Panics when the body does not compile or does not round-trip.
#[test]
fn native_generate_content_role_is_optional() {
    let native = json!({
        "provider": "google", "model": "gemini-3.8-flash", "format": "generate_content",
        "body": {
            "system_instruction": {"parts": [{"text": "Answer briefly."}]},
            "contents": [{"parts": [{"text": "hi"}]}],
        },
    });
    let prompt = compile(native.clone()).expect("role-less native compiles");
    assert_eq!(serde_json::to_value(&prompt).expect("prompt json"), native);
}

/// A compiled Prompt lends its retained authored form while the request
/// is unchanged, and stops lending it once an edit changes the request.
///
/// # Panics
///
/// Panics when the form is not borrowed, or a stale form survives an edit.
#[test]
fn authored_form_is_lent_only_while_the_request_is_unchanged() {
    let authored: AuthoredPrompt = serde_json::from_value(json!({"provider": "openai", "model": "m", "messages": [{"role": "user", "content": "{{claim}}"}], "response_format": {"type": "object", "properties": {"slot": {"type": "string"}}}}))
        .expect("authored decodes");
    let mut prompt = authored.compile().expect("compiles");
    assert!(matches!(
        prompt.authored().expect("authored form"),
        std::borrow::Cow::Borrowed(form) if *form == authored
    ));

    prompt
        .edit_response_schema_mut(
            &crate::prompt::PreparedSchemas::default(),
            "order",
            |schema| {
                schema["properties"]["slot"]["enum"] = json!(["order"]);
            },
        )
        .expect("narrowed schema is valid");
    let edited = prompt.authored().expect("native form");
    assert!(matches!(edited, std::borrow::Cow::Owned(_)));
    assert_ne!(*edited, authored);
}

/// The host's schema for a named verdict without data.
fn verdict_schema() -> Value {
    json!({"type": "object", "properties": {"outcome": {"type": "string"}}, "required": ["outcome"], "additionalProperties": false})
}

/// The data schema a verdict may declare.
fn verdict_data() -> Value {
    json!({"type": "object", "properties": {"score": {"type": "number"}}, "required": ["score"], "additionalProperties": false})
}

/// Compiles `authored` with a host that resolves the name `verdict`.
///
/// # Errors
///
/// Returns the compile refusal.
///
/// # Panics
///
/// Panics when `authored` does not decode or another name is resolved.
fn compile_verdict(authored: &Value) -> SkaldResult<crate::Prompt> {
    let resolve =
        |named: &super::NamedResponseFormat| -> SkaldResult<serde_json::Map<String, Value>> {
            assert_eq!(named.name(), "verdict");
            let mut schema = verdict_schema().as_object().expect("object").clone();
            if let Some(data) = named.data() {
                schema["properties"]["data"] = Value::Object(data.clone());
                schema["required"] = json!(["outcome", "data"]);
            }
            Ok(schema)
        };
    serde_json::from_value::<AuthoredPrompt>(authored.clone())
        .expect("authored decodes")
        .compile_with(resolve)
}

/// A portable OpenAI prompt answered in `format`.
fn verdict_prompt(format: &Value) -> Value {
    json!({"provider": "openai", "model": "m", "messages": [{"role": "user", "content": "{{claim}}"}], "response_format": format})
}

/// A native `format` prompt of `body` answered as a named verdict.
fn native_verdict(format: &str, provider: &str, body: &Value) -> Value {
    json!({"provider": provider, "model": "m", "format": format, "body": body, "response_format": "verdict"})
}

/// Proves a host-named `response_format`: scalar and expanded forms
/// resolve through the host into each destination's structured output,
/// the Prompt keeps serializing the authored form through binds, and
/// unresolved names refuse to render. OpenAI output for a named format is
/// non-strict.
///
/// # Panics
///
/// Panics when any compile, refusal, round-trip, or body assertion fails.
#[test]
fn named_verdict_formats_preserve_authored_forms() {
    let data = verdict_data();
    let portable = |format: Value| verdict_prompt(&format);

    for format in [
        json!("verdict"),
        json!({"kind": "verdict"}),
        json!({"kind": "verdict", "data": data}),
    ] {
        let authored = portable(format.clone());
        let prompt = compile_verdict(&authored).expect("named portable compiles");
        let ResponseType::JsonSchema { name, schema } = &prompt.response_type else {
            panic!("a resolved name is structured output");
        };
        assert_eq!(name, "response");
        assert_eq!(
            body(&prompt)["response_format"]["json_schema"]["strict"],
            false,
            "a named schema is outside OpenAI's strict subset"
        );
        assert_eq!(
            schema["properties"].get("data").is_some(),
            format.get("data").is_some(),
            "{format}"
        );
        assert_eq!(
            serde_json::to_value(&prompt).expect("json"),
            authored,
            "authored form kept"
        );
        let bound = prompt.bind(&[("claim", "x")]).expect("binds");
        assert!(
            bound.render(&[]).is_ok(),
            "a resolved name renders after binding"
        );

        let unresolved = compile(authored.clone()).expect("an unresolved name compiles");
        assert_eq!(unresolved.response_type, ResponseType::Text);
        assert_eq!(serde_json::to_value(&unresolved).expect("json"), authored);
        match unresolved.render(&[("claim", "x")]) {
            Err(SkaldError::PromptInvalid { field, .. }) => {
                assert_eq!(field, "response_format");
            }
            other => panic!("an unresolved name must not render: {other:?}"),
        }
    }
}

/// Proves native bodies take a named format beside `format` and `body`, and
/// OpenAI output for it is non-strict.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn native_bodies_take_a_named_verdict() {
    let data = verdict_data();
    let native =
        |format: &str, provider: &str, body: Value| native_verdict(format, provider, &body);
    let user = json!([{"role": "user", "content": "{{claim}}"}]);
    for (authored, pointer) in [
        (
            native(
                "chat_completion",
                "openai",
                json!({"messages": user, "seed": 7}),
            ),
            "/response_format/json_schema/schema",
        ),
        (
            native("responses", "openai", json!({"input": user})),
            "/text/format/schema",
        ),
        (
            native(
                "messages",
                "anthropic",
                json!({"messages": [{"role": "user", "content": [{"type": "text", "text": "{{claim}}"}]}], "max_tokens": 64}),
            ),
            "/output_config/format/schema",
        ),
        (
            native(
                "generate_content",
                "google",
                json!({"contents": [{"role": "user", "parts": [{"text": "{{claim}}"}]}]}),
            ),
            "/generation_config/response_json_schema",
        ),
    ] {
        let prompt =
            compile_verdict(&authored).unwrap_or_else(|error| panic!("{pointer}: {error}"));
        assert_eq!(
            body(&prompt).pointer(pointer),
            Some(&verdict_schema()),
            "{pointer}"
        );
        if authored["provider"] == "openai"
            && let Some(format) = pointer.strip_suffix("/schema")
        {
            assert_eq!(
                body(&prompt).pointer(&format!("{format}/strict")),
                Some(&json!(false)),
                "{pointer}"
            );
        }
        assert_eq!(
            serde_json::to_value(&prompt).expect("json"),
            authored,
            "authored form kept"
        );
    }
    assert_eq!(
        body(
            &compile_verdict(&native(
                "chat_completion",
                "openai",
                json!({"messages": user, "seed": 7})
            ))
            .expect("compiles")
        )["seed"],
        7,
        "unrelated native options survive"
    );
    for (format, pointer) in [
        ("chat_completion", "/response_format/json_schema/strict"),
        ("responses", "/text/format/strict"),
    ] {
        let messages = if format == "responses" {
            "input"
        } else {
            "messages"
        };
        let mut authored = native(format, "openai", json!({messages: user}));
        authored["response_format"] = json!({"kind": "verdict", "data": data});
        let prompt = compile_verdict(&authored).expect("named native data compiles");
        assert_eq!(
            body(&prompt).pointer(pointer),
            Some(&json!(false)),
            "{format}: declared data keeps a named format non-strict"
        );
        assert_eq!(serde_json::to_value(&prompt).expect("json"), authored);
    }
}

/// Proves native bodies refuse a named format beside their own response
/// settings, and a malformed expanded form does not decode.
///
/// # Panics
///
/// Panics when any compile, refusal, or body assertion fails.
#[test]
fn conflicting_or_malformed_verdicts_are_refused() {
    let portable = |format: Value| verdict_prompt(&format);
    let native =
        |format: &str, provider: &str, body: Value| native_verdict(format, provider, &body);
    let user = json!([{"role": "user", "content": "{{claim}}"}]);
    for (authored, field) in [
        (
            native(
                "chat_completion",
                "openai",
                json!({"messages": user, "response_format": {"type": "json_object"}}),
            ),
            "body.response_format",
        ),
        (
            native(
                "responses",
                "openai",
                json!({"input": user, "text": {"format": {"type": "json_object"}}}),
            ),
            "body.text.format",
        ),
        (
            native(
                "messages",
                "anthropic",
                json!({"messages": [], "max_tokens": 8, "output_config": {"format": {"type": "json_schema", "schema": verdict_schema()}}}),
            ),
            "body.output_config",
        ),
        (
            native(
                "generate_content",
                "google",
                json!({"contents": [], "generation_config": {"response_mime_type": "application/json"}}),
            ),
            "body.generation_config.response_mime_type",
        ),
        (
            native("system_one", "jev", json!({"state": "x", "questions": {}})),
            "response_format",
        ),
        (
            native(
                "decisions",
                "google",
                json!({"input": "x", "questions": {}}),
            ),
            "response_format",
        ),
        (
            {
                let mut both = native("chat_completion", "openai", json!({"messages": user}));
                both["response_format"] = verdict_schema();
                both
            },
            "response_format",
        ),
    ] {
        match compile_verdict(&authored) {
            Err(SkaldError::PromptInvalid { field: refused, .. }) => assert_eq!(refused, field),
            other => panic!("expected {field} refusal, got {other:?}"),
        }
    }
    assert!(
        serde_json::from_value::<AuthoredPrompt>(portable(json!({"kind": "verdict", "extra": 1})))
            .is_err()
    );
    assert!(serde_json::from_value::<AuthoredPrompt>(portable(json!(["verdict"]))).is_err());
}
