//! The Verifier engine's adapter to Skald.
//!
//! It implements the executor contracts of [`vala_verify_eval`], whose graph
//! calls them, and nothing of the execution's lifecycle or history.
//! [`AgentExecutor`] runs Agent blocks over the [`AgentResources`] one
//! execution's host supplies, Skald driving its turns and compaction;
//! [`ToolSession`] holds one attempt's tools, and [`QueuedSession`] resumes a
//! queued execution's turns from the [`SessionState`] its lifecycle supplies.
//! `verdict_from` is the one
//! conversion of a check's raw answer to its Verdict, which code checks reach
//! through [`CodeVerdict`].

mod agent;
mod session;
mod tools;
mod transform;

pub use agent::{
    AGENT_PHASE_DURATION_SECONDS, AgentCardResolver, AgentExecutor, AgentResources, EvidenceMedia,
    PromptCardResolver, block_error, session_belongs,
};
pub use session::{AgentSession, QueuedSession, SessionState};
// The Skald types a host names to supply [`AgentResources`].
pub use skald_agent::{
    Journal, JournalError, JournalEvent, SessionMemory, WyrdGatewayCall, WyrdGatewayCaller,
};
pub use skald_prompt::Prompt;
pub use skald_providers::ProviderError;
pub use skald_spec::{MediaRef, PreparedSchemas, ProviderResponse};
pub use skald_tool::{AgentTool, ToolError, ToolRegistry};
pub use tools::{
    AgentToolset, CodeTool, Delivery, ExternalBinding, ToolBridge, ToolLimits, ToolSession,
    carry_permit, hold_permit, tool_error,
};
pub use transform::VerdictTransformer;

use serde_json::Value;
use skald_spec::SharedSchema;
use vala_verify_eval::BlockError;
use wyrd_spec::card::verifier::CodeCheck;
use wyrd_spec::verification::execution::Verdict;

/// The Verdict format one code check declares, resolved before its code runs
/// so an invalid declaration spends no Python worker.
#[derive(Debug)]
pub struct CodeVerdict(SharedSchema);

impl CodeVerdict {
    /// The format `check` declares, or the plain Verdict when it declares
    /// none.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a declaration that is not a
    /// Verdict format.
    pub fn declared(check: &CodeCheck) -> Result<Self, BlockError> {
        let schema = check
            .response_schema()
            .map_err(|error| BlockError::Terminal {
                reason: format!("the code check format is invalid: {error}"),
            })?;
        Ok(Self(SharedSchema::new(Value::Object(schema))))
    }

    /// Decodes what the code returned, `answer`, through `verdict_from`, a
    /// citation omitting its locator citing the whole source.
    ///
    /// # Errors
    /// Returns `verdict_from`'s refusals.
    pub fn decode(
        &self,
        schemas: &PreparedSchemas,
        mut answer: Value,
    ) -> Result<Verdict, BlockError> {
        Verdict::spell_whole_source(&mut answer);
        verdict_from(schemas, &self.0, answer)
    }
}

/// Decodes a check's raw `response` as the Verdict its declared `schema`
/// describes.
///
/// The whole response must satisfy the exact declared schema, decode as a
/// [`Verdict`], and keep its custom `data` within the fixed bounds. Agent
/// and code checks share this rule; a refusal names the failing schema
/// location or limit, never the response contents or a path into them,
/// since returned dictionary keys are response contents. `schemas` reuses
/// the schema's compiled validator when an equal schema was prepared before;
/// the response is validated either way.
///
/// # Errors
/// Returns [`BlockError::Terminal`], which makes the requirement
/// inconclusive, for an invalid schema, a response the schema refuses, a
/// response that is not a Verdict, or data beyond its bounds.
fn verdict_from(
    schemas: &PreparedSchemas,
    schema: &SharedSchema,
    response: Value,
) -> Result<Verdict, BlockError> {
    let terminal = |reason: String| BlockError::Terminal { reason };
    let validator = schemas
        .validator(schema)
        .ok_or_else(|| terminal("the declared Verdict format is not a valid schema".to_owned()))?;
    if let Some(error) = validator.iter_errors(&response).next() {
        return Err(terminal(format!(
            "the check response violates its declared Verdict format at schema `{}`",
            error.schema_path()
        )));
    }
    let verdict: Verdict = serde_json::from_value(response)
        .map_err(|_| terminal("the check response is not a Verdict".to_owned()))?;
    verdict.check_data_bounds().map_err(terminal)?;
    Ok(verdict)
}

#[cfg(test)]
mod tests {
    //! Verdict decoding.

    use serde_json::json;

    use super::*;

    /// A declared data schema keeps its own reference root once embedded in
    /// the Verdict envelope: `#/properties/reason` names the data's integer
    /// field, not the Verdict's string reason, with or without a declared
    /// 2020-12 `$schema`; `prefixItems` still constrains a tuple; a `$ref`'s
    /// siblings still apply; and definitions named like the Verdict's own
    /// resolve to the author's.
    ///
    /// # Panics
    /// Panics when a composed schema accepts bad data or refuses good data.
    #[test]
    fn verdict_data_keeps_its_schema_resource() {
        let cases = [
            (
                json!({"type": "object", "additionalProperties": false,
                    "required": ["reason", "copy", "pair"],
                    "properties": {
                        "reason": {"type": "integer"},
                        "copy": {"$ref": "#/properties/reason"},
                        "pair": {"type": "array", "prefixItems": [{"type": "string"}, {"type": "integer"}]}}}),
                json!({"reason": 1, "copy": 2, "pair": ["a", 1]}),
                vec![
                    json!({"reason": 1, "copy": "wrong", "pair": ["a", 1]}),
                    json!({"reason": 1, "copy": 2, "pair": [1, "a"]}),
                ],
            ),
            (
                json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
                    "required": ["reason", "copy"],
                    "properties": {"reason": {"type": "integer"}, "copy": {"$ref": "#/properties/reason"}}}),
                json!({"reason": 1, "copy": 2}),
                vec![json!({"reason": 1, "copy": "wrong"})],
            ),
            (
                json!({"type": "object", "required": ["cite"],
                    "properties": {"cite": {"$ref": "#/definitions/Citation", "maximum": 1}},
                    "definitions": {"Citation": {"type": "integer"}}}),
                json!({"cite": 1}),
                vec![json!({"cite": 3}), json!({"cite": {"slot": "deck"}})],
            ),
            (
                json!({"type": "object", "required": ["cite"],
                    "properties": {"cite": {"$ref": "#/$defs/Citation"}},
                    "$defs": {"Citation": {"type": "string"}}}),
                json!({"cite": "p3"}),
                vec![json!({"cite": 3})],
            ),
        ];
        let response = |data: Value| json!({"outcome": "passed", "reason": "judged", "citations": [], "data": data});
        for (data, good, bad) in cases {
            let format: skald_spec::NamedResponseFormat =
                serde_json::from_value(json!({"kind": "verdict", "data": data})).expect("format");
            let schema = SharedSchema::new(Value::Object(
                Verdict::response_format(&format).expect("resolves"),
            ));
            let verdict =
                verdict_from(&PreparedSchemas::default(), &schema, response(good.clone()))
                    .unwrap_or_else(|error| panic!("{good}: {error}"));
            assert_eq!(serde_json::to_value(verdict.data).expect("data"), good);
            for bad in bad {
                assert!(
                    matches!(
                        verdict_from(&PreparedSchemas::default(), &schema, response(bad.clone())),
                        Err(BlockError::Terminal { .. })
                    ),
                    "{bad}"
                );
            }
        }
    }

    /// A warm prepared Verdict format still refuses a response its schema
    /// refuses, a non-Verdict, and custom data beyond the depth bound, and a
    /// changed format is judged by its own schema rather than a stale one.
    ///
    /// # Panics
    /// Panics when a warm format accepts what it refuses cold, or a changed
    /// format reuses the previous validator.
    #[test]
    fn prepared_verdict_keeps_validation_and_data_bounds() {
        let schemas = PreparedSchemas::default();
        let format = |data: Value| {
            let format: skald_spec::NamedResponseFormat =
                serde_json::from_value(json!({"kind": "verdict", "data": data})).expect("format");
            SharedSchema::new(Value::Object(
                Verdict::response_format(&format).expect("resolves"),
            ))
        };
        let integers = format(json!({"type": "object", "additionalProperties": true}));
        let response = |data: Value| json!({"outcome": "passed", "reason": "judged", "citations": [], "data": data});
        let mut deep = json!(1);
        for _ in 0..=wyrd_spec::verification::execution::MAX_VERDICT_DATA_DEPTH {
            deep = json!({"n": deep});
        }
        for _ in 0..2 {
            let verdict =
                verdict_from(&schemas, &integers, response(json!({"n": 1}))).expect("valid");
            assert_eq!(
                verdict.outcome,
                wyrd_spec::verification::VerificationVerdict::Passed
            );
            for refused in [
                json!({"outcome": "passed", "reason": "judged", "citations": [], "data": 1}),
                json!({"outcome": "maybe", "reason": "judged", "citations": []}),
                response(deep.clone()),
            ] {
                assert!(
                    matches!(
                        verdict_from(&schemas, &integers, refused.clone()),
                        Err(BlockError::Terminal { .. })
                    ),
                    "{refused}"
                );
            }
        }
        let strings = format(json!({"type": "object", "additionalProperties": {"type": "string"}}));
        assert!(verdict_from(&schemas, &strings, response(json!({"n": 1}))).is_err());
        assert!(verdict_from(&schemas, &strings, response(json!({"n": "1"}))).is_ok());
        assert!(verdict_from(&schemas, &integers, response(json!({"n": 1}))).is_ok());
    }

    /// An authored Verdict carrying custom data decodes only as its declared
    /// format describes it: neither a server-owned `detail` beside the data
    /// nor data of another type is accepted, whatever the outcome.
    ///
    /// # Panics
    /// Panics when a declared answer is refused or an undeclared one accepted.
    #[test]
    fn authored_verdict_cannot_assign_server_detail() {
        let format: skald_spec::NamedResponseFormat = serde_json::from_value(json!({
            "kind": "verdict",
            "data": {"type": "object", "required": ["detail"], "additionalProperties": false,
                "properties": {"detail": {"type": "string"}}}
        }))
        .expect("format");
        let schema = SharedSchema::new(Value::Object(
            Verdict::response_format(&format).expect("resolves"),
        ));
        let decode = |answer: Value| verdict_from(&PreparedSchemas::default(), &schema, answer);
        let citation =
            json!({"slot": "answer", "locator": {"json_pointer": "/text"}, "quote": "valid"});
        for outcome in ["passed", "failed", "inconclusive"] {
            for citations in [json!([]), json!([citation])] {
                let answer = json!({"outcome": outcome, "reason": "cannot establish scope",
                    "citations": citations, "data": {"detail": "abstention"}});
                let verdict = decode(answer.clone()).expect("schema valid");
                assert_eq!(json!(verdict.data), answer["data"]);
                let mut spoof = answer.clone();
                spoof["detail"] = json!("abstention");
                let mut malformed = answer;
                malformed["data"]["detail"] = json!(false);
                for invalid in [spoof, malformed] {
                    assert!(matches!(decode(invalid), Err(BlockError::Terminal { .. })));
                }
            }
        }
    }

    /// A refusal names where the declared schema failed, never where the
    /// returned data did, so a dictionary key the check returned stays out
    /// of the retained reason.
    ///
    /// # Panics
    /// Panics when the refusal is not terminal or echoes the returned key.
    #[test]
    fn verdict_refusal_omits_returned_keys() {
        let format: skald_spec::NamedResponseFormat = serde_json::from_value(json!({
            "kind": "verdict",
            "data": {"type": "object", "additionalProperties": {"type": "integer"}}
        }))
        .expect("format");
        let schema = SharedSchema::new(Value::Object(
            Verdict::response_format(&format).expect("resolves"),
        ));
        let secret = "customer-secret@example.test";
        let response = json!({"outcome": "passed", "reason": "judged", "citations": [],
            "data": {"nested": 1, secret: "wrong"}});
        match verdict_from(&PreparedSchemas::default(), &schema, response) {
            Err(BlockError::Terminal { reason }) => {
                assert!(!reason.contains("customer-secret"), "{reason}");
            }
            other => panic!("expected a terminal refusal, got {other:?}"),
        }
    }
}
