//! Shared MCP tool descriptor and argument-decoding helpers built from
//! `wyrd-spec` JSON Schema types.
//!
//! Domain crates (`wyrd-server-registry`, `wyrd-server-analytics`, etc.) build
//! their canonical MCP tool descriptors here so both hosted verification tools
//! and inbound `/mcp` registration share one definition without duplication.

use std::sync::Arc;

use rmcp::model::{Tool, ToolAnnotations};
use schemars::{JsonSchema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde_json::{Map as JsonMap, Value as JsonValue};
use wyrd_spec::error::WyrdError;

/// Derive one tool schema from the Rust type the tool actually speaks.
///
/// # Panics
/// Panics when the derived schema is not a JSON object, which the `JsonSchema`
/// derive cannot produce for a struct.
#[must_use]
pub fn schema_of<T: JsonSchema>() -> Arc<JsonMap<String, JsonValue>> {
    let root = SchemaGenerator::default().into_root_schema_for::<T>();
    let JsonValue::Object(schema) = root.to_value() else {
        panic!("a derived struct schema is a JSON object");
    };
    Arc::new(schema)
}

/// Build one tool descriptor around the types it actually speaks.
///
/// Both schemas come from the shared `wyrd-spec` DTOs the handler deserializes
/// and returns, so the advertised contract is the parsed one.
#[must_use]
pub fn tool<I, O>(
    name: &'static str,
    title: &str,
    description: &'static str,
    read_only: bool,
) -> Tool
where
    I: JsonSchema,
    O: JsonSchema,
{
    Tool::new(name, description, schema_of::<I>())
        .with_raw_output_schema(schema_of::<O>())
        .with_title(title)
        .annotate({
            let mut annotations = ToolAnnotations::default().read_only(read_only);
            annotations.destructive_hint = Some(!read_only);
            annotations
        })
}

/// Decode a tool's closed argument object.
///
/// # Errors
/// Returns [`WyrdError::Validation`] when the arguments are absent or do not
/// match the advertised schema.
pub fn parse_args<T: DeserializeOwned>(
    arguments: Option<JsonMap<String, JsonValue>>,
    tool: &str,
) -> Result<T, WyrdError> {
    let arguments = arguments.ok_or_else(|| WyrdError::Validation {
        message: format!("{tool} requires arguments"),
        details: serde_json::json!({ "tool": tool }),
    })?;
    serde_json::from_value(JsonValue::Object(arguments)).map_err(|error| WyrdError::Validation {
        message: format!("{tool} arguments are invalid: {error}"),
        details: serde_json::json!({ "tool": tool }),
    })
}
