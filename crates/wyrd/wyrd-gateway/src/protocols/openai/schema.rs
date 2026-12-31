//! The JSON Schema a Chat Completions request constrains its answer with, read
//! for translation.
//!
//! A target that accepts a keyword it does not enforce would weaken what the
//! caller asked for without saying so. This module walks the schema once for
//! every target; which keywords a target enforces is that target's own
//! [`SchemaRules`], kept in its protocol module.

use std::collections::HashMap;
use std::ptr;

use serde_json::{Map, Value};

use crate::protocols::UnsupportedRequest;
use crate::request::RequestJson;

/// Request path of the schema, which every rejection extends.
const ROOT: &str = "response_format.json_schema.schema";

/// How one translated target reads a JSON Schema.
pub(crate) struct SchemaRules {
    /// Adapter name used in rejections.
    pub(crate) adapter: &'static str,
    /// The first keyword of one schema object that the target does not enforce
    /// as written, or that it needs and the object lacks. Nested schemas are
    /// judged on their own.
    pub(crate) unenforced: fn(&Map<String, Value>) -> Option<&str>,
    /// Whether every `$ref` must name a root definition and definitions may
    /// not contain themselves. Otherwise references are the provider's to
    /// judge.
    pub(crate) acyclic: bool,
}

/// Whether `keyword` only describes a schema, so that a target ignoring it
/// answers under the same constraints.
pub(crate) fn describes(keyword: &str) -> bool {
    matches!(
        keyword,
        "$schema"
            | "$comment"
            | "title"
            | "description"
            | "default"
            | "examples"
            | "deprecated"
            | "readOnly"
            | "writeOnly"
    )
}

/// One schema of the document, linked to the schema that holds it so that its
/// path is written only for a rejection.
struct Node<'a> {
    /// The schema, which must turn out to be an object.
    schema: &'a Value,
    /// Position of the schema holding it and where it stands there, or `None`
    /// for the root.
    place: Option<(usize, Place<'a>)>,
    /// The root definition it belongs to, if any.
    definition: Option<&'a Value>,
}

/// Where a nested schema stands in the one that holds it.
#[derive(Clone, Copy)]
enum Place<'a> {
    /// The keyword's own value.
    Keyword(&'a str),
    /// The keyword's member of this name.
    Named(&'a str, &'a str),
    /// The keyword's item at this position.
    Item(&'a str, usize),
}

/// Checks that a translated target enforces every keyword of the schema the
/// Chat `body` constrains its answer with. A body without one passes.
///
/// Decodes the `response_format` member alone, and walks it without recursion,
/// so nesting is bounded by what the body's decode accepted.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the keyword that
/// [`SchemaRules::unenforced`] finds, a nested schema that is not an object, or,
/// for [acyclic](SchemaRules::acyclic) rules, a `$ref` that names no root
/// definition and a schema whose definitions contain themselves.
pub(crate) fn check(body: &RequestJson, rules: &SchemaRules) -> Result<(), UnsupportedRequest> {
    let format = body.member("response_format");
    let Some(root) = format
        .as_ref()
        .and_then(|format| format.pointer("/json_schema/schema"))
    else {
        return Ok(());
    };
    let mut nodes = vec![Node {
        schema: root,
        place: None,
        definition: None,
    }];
    let mut references = Vec::new();
    let mut at = 0;
    while let Some(&Node {
        schema, definition, ..
    }) = nodes.get(at)
    {
        let fault = |keyword: Option<&str>| {
            UnsupportedRequest::new(
                path(&nodes, at, keyword),
                format!(
                    "the {} adapter cannot enforce this part of the schema",
                    rules.adapter
                ),
            )
        };
        let members = schema.as_object().ok_or_else(|| fault(None))?;
        if let Some(keyword) = (rules.unenforced)(members) {
            return Err(fault(Some(keyword)));
        }
        if let Some(target) = members.get("$ref").filter(|_| rules.acyclic) {
            let to = target.as_str().and_then(|to| root_definition(root, to));
            let to = to.ok_or_else(|| fault(Some("$ref")))?;
            references.extend(definition.map(|from| (from, to)));
        }
        if let Some(keyword) = members
            .iter()
            .find_map(|(keyword, value)| malformed(keyword, value).then_some(keyword))
        {
            return Err(fault(Some(keyword)));
        }
        for (keyword, value) in members {
            nest(&mut nodes, at, keyword, value);
        }
        at += 1;
    }
    if recursive(&references) {
        return Err(UnsupportedRequest::new(
            ROOT,
            format!(
                "the {} adapter does not support recursive schemas",
                rules.adapter
            ),
        ));
    }
    Ok(())
}

/// Request path of the schema at `at` in `nodes`, or of its `keyword`.
///
/// # Panics
///
/// Never for a position within `nodes`: each node is added after the one that
/// holds it, so every link points at an earlier node.
fn path(nodes: &[Node<'_>], mut at: usize, keyword: Option<&str>) -> String {
    let mut steps = Vec::new();
    while let Some((holder, place)) = nodes[at].place {
        steps.push(place);
        at = holder;
    }
    let mut path = ROOT.to_owned();
    for place in steps.into_iter().rev() {
        match place {
            Place::Keyword(keyword) => path.extend([".", keyword]),
            Place::Named(keyword, name) => path.extend([".", keyword, ".", name]),
            Place::Item(keyword, index) => {
                path.extend([".", keyword, "[", &index.to_string(), "]"]);
            }
        }
    }
    if let Some(keyword) = keyword {
        path.extend([".", keyword]);
    }
    path
}

/// Whether `keyword` must hold schemas by name or in a list and `value` does
/// not.
fn malformed(keyword: &str, value: &Value) -> bool {
    match keyword {
        "properties" | "$defs" | "definitions" => !value.is_object(),
        "anyOf" | "oneOf" | "allOf" | "prefixItems" => !value.is_array(),
        _ => false,
    }
}

/// Adds the schemas that `keyword: value` of the schema at `holder` holds to
/// `nodes`. A boolean `additionalProperties` holds none.
///
/// # Panics
///
/// Never for a `holder` within `nodes`, which the walk passes.
fn nest<'a>(nodes: &mut Vec<Node<'a>>, holder: usize, keyword: &'a str, value: &'a Value) {
    let definition = nodes[holder].definition;
    let defines = holder == 0 && matches!(keyword, "$defs" | "definitions");
    let node = |schema: &'a Value, place| Node {
        schema,
        place: Some((holder, place)),
        definition: if defines { Some(schema) } else { definition },
    };
    match (keyword, value) {
        ("properties" | "$defs" | "definitions", Value::Object(schemas)) => nodes.extend(
            schemas
                .iter()
                .map(|(name, schema)| node(schema, Place::Named(keyword, name))),
        ),
        ("anyOf" | "oneOf" | "allOf" | "prefixItems", Value::Array(schemas)) => nodes.extend(
            schemas
                .iter()
                .enumerate()
                .map(|(index, schema)| node(schema, Place::Item(keyword, index))),
        ),
        ("additionalProperties", Value::Bool(_)) => {}
        ("items" | "additionalProperties", schema) => {
            nodes.push(node(schema, Place::Keyword(keyword)));
        }
        _ => {}
    }
}

/// The definition at the root of the schema `root` that `reference` names, or
/// `None` for any other reference.
fn root_definition<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    let name = pointer
        .strip_prefix("/$defs/")
        .or_else(|| pointer.strip_prefix("/definitions/"))?;
    (!name.contains('/')).then(|| root.pointer(pointer))?
}

/// Whether following `references`, each from one root definition to another,
/// can return to the definition it started from.
///
/// Definitions nothing refers to are set aside one by one, with the references
/// they hold; what remains refers to itself. Definitions are told apart by
/// where they stand in the document, not by content.
fn recursive(references: &[(&Value, &Value)]) -> bool {
    let mut held: HashMap<*const Value, Vec<*const Value>> = HashMap::new();
    let mut referrers: HashMap<*const Value, usize> = HashMap::new();
    for (from, to) in references {
        let to = ptr::from_ref(*to);
        held.entry(ptr::from_ref(*from)).or_default().push(to);
        *referrers.entry(to).or_default() += 1;
    }
    let mut free: Vec<_> = held
        .keys()
        .filter(|definition| !referrers.contains_key(*definition))
        .copied()
        .collect();
    while let Some(definition) = free.pop() {
        for to in held.remove(&definition).unwrap_or_default() {
            if let Some(left) = referrers.get_mut(&to) {
                *left -= 1;
                if *left == 0 {
                    free.push(to);
                }
            }
        }
    }
    !held.is_empty()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use wyrd_spec::gateway::GatewayOperation;

    use crate::adapter::tests::{prepare, targets};
    use crate::protocols::IngressDialect;
    use crate::snapshot::PreparedDeployment;

    /// The member a Chat request answered under `schema` is refused for on
    /// `target`, or `None` when it is accepted.
    fn refusal(target: &PreparedDeployment, schema: &Value) -> Option<String> {
        let body = json!({
            "model": "m", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}],
            "response_format": {"type": "json_schema", "json_schema": {"name": "s", "schema": schema}},
        });
        let (ingress, chat) = (IngressDialect::OpenAi, GatewayOperation::ChatCompletions);
        prepare(ingress, chat, false, &body, target, None)
            .err()
            .map(|error| error.field)
    }

    /// A closed object whose one property `p` has `schema`, with `extra`
    /// members.
    fn holding(schema: &Value, extra: &Value) -> Value {
        let mut object = json!({
            "type": "object", "properties": {"p": schema},
            "required": ["p"], "additionalProperties": false,
        });
        object
            .as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        object
    }

    /// Each translated target accepts the keywords it enforces and refuses, by
    /// path, those it would ignore or reject; a native target judges its own.
    /// Property names that look like keywords are names.
    ///
    /// # Panics
    ///
    /// Panics when a target accepts, refuses or names another keyword.
    #[test]
    fn each_target_keeps_or_refuses_every_keyword() {
        let [native, anthropic, google] = targets();
        let kept = "";
        // A property schema, then the keyword Anthropic and Google refuse.
        for (schema, by_anthropic, by_google) in [
            (json!({"type": "string", "enum": ["a", "b"]}), kept, kept),
            (
                json!({"type": "integer", "title": "N", "description": "d", "default": 1}),
                kept,
                kept,
            ),
            (
                json!({"type": ["string", "null"], "format": "date"}),
                kept,
                kept,
            ),
            (
                json!({"type": "array", "items": {"type": "number"}, "minItems": 1}),
                kept,
                kept,
            ),
            (
                json!({"anyOf": [{"type": "string"}, {"type": "null"}], "title": "T"}),
                kept,
                kept,
            ),
            (holding(&json!({"type": "boolean"}), &json!({})), kept, kept),
            (
                holding(
                    &json!({"type": "string"}),
                    &json!({"properties": {"not": {"type": "string"}, "minLength": {"type": "null"}}}),
                ),
                kept,
                kept,
            ),
            (json!({"type": "integer", "minimum": 1}), "minimum", kept),
            (
                json!({"type": "array", "items": {"type": "string"}, "maxItems": 3}),
                "maxItems",
                kept,
            ),
            (
                json!({"type": "array", "items": {"type": "string"}, "minItems": 2}),
                "minItems",
                kept,
            ),
            (json!({"oneOf": [{"type": "string"}]}), "oneOf", "oneOf"),
            (
                json!({"type": "object", "properties": {}}),
                "additionalProperties",
                kept,
            ),
            (
                json!({"type": "object", "additionalProperties": {"type": "string"}}),
                "additionalProperties",
                kept,
            ),
            (json!({"format": "color"}), "format", "format"),
            (json!({"type": "string", "format": "uuid"}), kept, "format"),
            (json!({"type": "string", "pattern": "^a$"}), kept, "pattern"),
            (json!({"const": "a"}), kept, "const"),
            (json!({"allOf": [{"type": "string"}]}), kept, "allOf"),
            (json!({"enum": ["a", null]}), kept, "enum"),
            (
                json!({"type": "string", "minLength": 2}),
                "minLength",
                "minLength",
            ),
            (
                json!({"type": "integer", "multipleOf": 5}),
                "multipleOf",
                "multipleOf",
            ),
            (
                json!({"type": "array", "uniqueItems": true}),
                "uniqueItems",
                "uniqueItems",
            ),
            (json!({"not": {"type": "string"}}), "not", "not"),
            (json!({"enum": [{"a": 1}]}), "enum", "enum"),
            (
                json!({"anyOf": [{"type": "string"}], "type": "string"}),
                "anyOf",
                "anyOf",
            ),
            (
                json!({"allOf": [{"type": "string"}, {"anyOf": []}]}),
                "allOf",
                "allOf",
            ),
        ] {
            let schema = holding(&schema, &json!({}));
            for (target, keyword) in [(&anthropic, by_anthropic), (&google, by_google)] {
                let path = "response_format.json_schema.schema.properties.p";
                let expected = (keyword != kept).then(|| format!("{path}.{keyword}"));
                assert_eq!(refusal(target, &schema), expected, "{schema}");
            }
            assert_eq!(refusal(&native, &schema), None, "{schema}");
        }
    }

    /// An unenforced keyword is found wherever a schema may stand, and what is
    /// not a schema there is refused too.
    ///
    /// # Panics
    ///
    /// Panics when a nested keyword is missed or named by another path.
    #[test]
    fn keywords_are_judged_at_every_depth() {
        let [_, anthropic, google] = targets();
        let odd = json!({"type": "string", "minLength": 1});
        for (schema, path) in [
            (json!({"type": "array", "items": odd}), "items.minLength"),
            (
                json!({"anyOf": [{"type": "null"}, odd]}),
                "anyOf[1].minLength",
            ),
            (holding(&odd, &json!({})), "properties.p.minLength"),
            (json!({"type": "array", "items": true}), "items"),
        ] {
            let field = format!("response_format.json_schema.schema.properties.p.{path}");
            for target in [&anthropic, &google] {
                assert_eq!(
                    refusal(target, &holding(&schema, &json!({}))),
                    Some(field.clone())
                );
            }
        }
        let unused = holding(&json!({"type": "null"}), &json!({"$defs": {"d": odd}}));
        let field = "response_format.json_schema.schema.$defs.d.minLength";
        assert_eq!(refusal(&anthropic, &unused).as_deref(), Some(field));
    }

    /// Anthropic keeps references to root definitions, shared ones included,
    /// and refuses any other reference and definitions that contain
    /// themselves, directly or through another. Google unrolls those itself.
    ///
    /// # Panics
    ///
    /// Panics when a reference is judged otherwise.
    #[test]
    fn references_must_resolve_without_recursion() {
        let [_, anthropic, google] = targets();
        let to = |name: &str| json!({"$ref": format!("#/$defs/{name}")});
        let root = "response_format.json_schema.schema";
        let reference = format!("{root}.properties.p.$ref");
        let text = json!({"type": "string"});
        for (property, definitions, expected) in [
            (
                to("a"),
                json!({"a": holding(&to("b"), &json!({})), "b": text}),
                None,
            ),
            (
                to("a"),
                json!({"a": {"anyOf": [to("c"), to("b")]}, "b": to("c"), "c": text}),
                None,
            ),
            (to("a~1b"), json!({"a/b": text}), None),
            (
                to("a"),
                json!({"a": holding(&to("a"), &json!({}))}),
                Some(root),
            ),
            (
                to("a"),
                json!({"a": holding(&to("b"), &json!({})), "b": {"type": "array", "items": to("a")}}),
                Some(root),
            ),
            (to("missing"), json!({"a": text}), Some(&*reference)),
            (
                json!({"$ref": "https://x.example/s.json"}),
                json!({}),
                Some(&*reference),
            ),
            (json!({"$ref": "#"}), json!({}), Some(&*reference)),
        ] {
            let schema = holding(&property, &json!({"$defs": definitions}));
            assert_eq!(
                refusal(&anthropic, &schema).as_deref(),
                expected,
                "{schema}"
            );
            assert_eq!(refusal(&google, &schema), None, "{schema}");
        }
    }
}
