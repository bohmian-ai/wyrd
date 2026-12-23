//! Canonical MCP tool descriptors and typed argument helpers for the Bifrost
//! analytics domain.
//!
//! Consumed by both hosted verification tools (`wyrd-server-verification`) and
//! the inbound `/mcp` adapter (`wyrd-server-mcp`) so there is one source of
//! truth for Bifrost tool schemas and projections.

use std::sync::Arc;

use rmcp::model::{Tool, ToolAnnotations};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use wyrd_spec::vala::api::{BifrostTableEntry, MAX_TABLE_PAGE};

use crate::query::collect::input_schema;

/// Wire name of the compact authorized table listing.
pub const LIST_TABLES: &str = "bifrost.list_tables";
/// Wire name of the full schema and physical-layout description.
pub const DESCRIBE_TABLE: &str = "bifrost.describe_table";
/// Wire name of the `WHERE`-predicate validation.
pub const VALIDATE_PREDICATE: &str = "bifrost.validate_predicate";
/// Wire name of the bounded read-only query.
pub const QUERY: &str = crate::query::collect::QUERY;
/// Wire name of the executed-profile reopen from query history.
pub const QUERY_PROFILE: &str = "bifrost.query_profile";

/// Arguments accepted by [`DESCRIBE_TABLE`].
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescribeTableArguments {
    /// Fully qualified Bifrost namespace as the catalog spells it.
    pub namespace: String,
    /// Table name within that namespace.
    pub name: String,
}

/// Project one catalog entry onto the three fields a listing carries.
#[must_use]
pub fn compact_entry(entry: &BifrostTableEntry) -> JsonValue {
    serde_json::json!({
        "namespace": entry.namespace,
        "name": entry.name,
        "status": entry.status,
    })
}

/// The exact catalog every ordinary Wyrd server advertises for Bifrost reads.
#[must_use]
pub fn descriptors() -> Vec<Tool> {
    vec![
        list_tables_tool(),
        describe_table_tool(),
        query_tool(),
        validate_predicate_tool(),
        query_profile_tool(),
    ]
}

/// Build one read-only tool descriptor from its static input schema.
fn read_tool(
    name: &'static str,
    title: &str,
    description: &'static str,
    schema: JsonValue,
) -> Tool {
    let JsonValue::Object(schema) = schema else {
        unreachable!("every Bifrost tool input schema is a JSON object")
    };
    Tool::new(name, description, Arc::new(schema))
        .with_title(title)
        .annotate(ToolAnnotations::default().read_only(true))
}

/// Descriptor for the compact authorized table listing.
fn list_tables_tool() -> Tool {
    read_tool(
        LIST_TABLES,
        "List Bifrost tables",
        "List the Bifrost tables this caller's tenant is authorized to read, as compact \
         namespace, name, and status entries. With no arguments it lists every table; with \
         any of prefix, after, or limit it returns one page in byte order of namespace.name.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "prefix": {
                    "type": "string",
                    "description": "Only tables whose namespace.name starts with this, case-sensitive, such as bifrost.traces."
                },
                "after": {
                    "type": "string",
                    "description": "Only tables whose namespace.name sorts after this: the last name of the previous page."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_TABLE_PAGE,
                    "description": "Most entries to return; defaults to the maximum when prefix or after is set."
                }
            },
            "additionalProperties": false
        }),
    )
}

/// Descriptor for the full schema and physical-layout description.
fn describe_table_tool() -> Tool {
    read_tool(
        DESCRIBE_TABLE,
        "Describe a Bifrost table",
        "Describe one authorized Bifrost table: every field with its metadata, the event-time \
         partition granularity, the ordered sort keys, and the Bloom-filtered columns.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "namespace": {
                    "type": "string",
                    "description": "Fully qualified Bifrost namespace, e.g. `bifrost.bifrost`."
                },
                "name": {
                    "type": "string",
                    "description": "Table name within the namespace."
                }
            },
            "required": ["namespace", "name"],
            "additionalProperties": false
        }),
    )
}

/// Descriptor for the bounded read-only query.
fn query_tool() -> Tool {
    read_tool(
        QUERY,
        "Query Bifrost",
        "Run one bounded read-only SELECT against this caller's authorized Bifrost tables and \
         return the complete result. Wyrd selects the execution path; the caller cannot. \
         Prefix EXPLAIN for the plan without executing it, or EXPLAIN ANALYZE to execute it \
         and return the plan with operator metrics.",
        input_schema(),
    )
}

/// Descriptor for the `WHERE`-predicate validation.
fn validate_predicate_tool() -> Tool {
    read_tool(
        VALIDATE_PREDICATE,
        "Validate a Bifrost predicate",
        "Check one WHERE predicate over an authorized Bifrost table without running a query, and \
         return it normalized. Only the table's columns, literals, comparisons, AND/OR/NOT, IS \
         [NOT] NULL, IN, BETWEEN, LIKE, and ILIKE are allowed, up to 8 KiB; a blank predicate \
         normalizes to an empty string.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "namespace": {
                    "type": "string",
                    "description": "Fully qualified Bifrost namespace, e.g. `bifrost.logs`."
                },
                "name": {
                    "type": "string",
                    "description": "Table name within the namespace."
                },
                "expression": {
                    "type": "string",
                    "description": "The predicate without the WHERE keyword, e.g. `severity_number >= 17`."
                }
            },
            "required": ["namespace", "name", "expression"],
            "additionalProperties": false
        }),
    )
}

/// Descriptor for the executed-profile reopen.
fn query_profile_tool() -> Tool {
    read_tool(
        QUERY_PROFILE,
        "Reopen a query profile",
        "Return the executed profile a bifrost.query run with profile=true recorded, by its \
         request_id, without running the query again. Only its creator or a holder of \
         audit:read may reopen it, and only while still holding read access to every table, \
         Card, and payload the query read.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "request_id": {
                    "type": "string",
                    "description": "The profiled run's request_id, as terminal.profile.request_id reports it."
                }
            },
            "required": ["request_id"],
            "additionalProperties": false
        }),
    )
}
