//! Progressive discovery contracts shared by public MCP and hosted Agents.
//!
//! Both boundaries expose a small fixed set of controls over a larger
//! catalog: search or browse concise records, describe one entry's exact
//! schema, and invoke one entry by ID with its argument object. Public MCP
//! catalogs the caller-visible operations (`wyrd.search_operations`,
//! `wyrd.describe_operation`, `wyrd.read`, `wyrd.write`); a Wyrd-bound Agent
//! catalogs only its selected tools (`wyrd.search_tools`,
//! `wyrd.describe_tool`, `wyrd.tool`). The catalogs differ; the shapes and
//! bounds here are shared. Discovery grants no permission: the selected
//! entry authorizes its exact target when invoked.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Results one search page returns when the request names no limit.
pub const DEFAULT_SEARCH_LIMIT: u32 = 20;

/// Most results one search page returns.
pub const MAX_SEARCH_LIMIT: u32 = 20;

/// Most tool IDs one `wyrd.describe_tool` batch request may name.
pub const MAX_DESCRIBE_TOOLS: usize = 10;

/// Most Unicode scalar values of a search query.
pub const MAX_QUERY_CHARS: usize = 256;

/// Most bytes of a catalog identifier a control accepts.
pub const MAX_ID_BYTES: usize = 256;

/// Whether an entry only reads or may change state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Reads without changing state.
    Read,
    /// May create, change, delete, or start work.
    Write,
}

impl Effect {
    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// When resource authorization happens: always at invocation, against the
/// exact target, because discovery names no resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Authorization {
    /// The invoked entry authorizes its exact target on every call.
    EvaluatedOnCall,
}

/// Input of `wyrd.search_operations`; every field is optional and an empty
/// request browses the caller-visible catalog by identifier.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchOperationsRequest {
    /// Words or an exact operation ID, at most 256 characters; omit to browse.
    #[serde(default)]
    pub query: Option<String>,
    /// Keep only this exact namespace, such as `gateway`.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Keep only reads or only writes.
    #[serde(default)]
    pub effect: Option<Effect>,
    /// Results per page; default 20, at most 20.
    #[serde(default)]
    pub limit: Option<u32>,
    /// A previous page's `next_cursor`, with the same query and filters.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One operation as search returns it: no schema, no tenant data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationSummary {
    /// The operation ID to describe or invoke.
    pub operation: String,
    /// What it does, in one line.
    pub summary: String,
    /// Its namespace, the ID's prefix before the first `.`.
    pub namespace: String,
    /// Read or write.
    pub effect: Effect,
    /// The tool that invokes it: a direct tool, `wyrd.read`, or `wyrd.write`.
    pub invoke_with: String,
}

/// One page of `wyrd.search_operations` results.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchOperationsResponse {
    /// Matches, best first; an empty query lists by ID.
    pub operations: Vec<OperationSummary>,
    /// Pass back as `cursor` with the same query and filters for more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Input of `wyrd.describe_operation`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeOperationRequest {
    /// The operation ID, as search returns it.
    pub operation: String,
}

/// One operation's exact contract.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationDefinition {
    /// The operation ID.
    pub operation: String,
    /// Display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The complete description, including domain prerequisites.
    pub description: String,
    /// The exact JSON Schema of `arguments`.
    pub input_schema: Map<String, Value>,
    /// The JSON Schema of its structured result, when it declares one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Map<String, Value>>,
    /// The operation's own MCP tool annotations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
    /// Read or write.
    pub effect: Effect,
    /// The tool that invokes it.
    pub invoke_with: String,
    /// Coarse MCP scope alternatives that show this write: any one inner
    /// list suffices, and every scope in it is needed. Empty means no extra
    /// MCP scope; it never means no domain authorization.
    pub scopes: Vec<Vec<String>>,
    /// Resource authorization happens at invocation.
    pub authorization: Authorization,
}

/// Input of `wyrd.read` and `wyrd.write`: one operation and its arguments.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InvokeOperationRequest {
    /// The operation ID; describe it for its argument schema.
    pub operation: String,
    /// The operation's own argument object; `{}` when it takes none.
    pub arguments: Map<String, Value>,
}

/// Input of a hosted Agent's `wyrd.search_tools`; an empty request browses
/// the selected tools by ID.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchToolsRequest {
    /// Words or an exact tool ID, at most 256 characters; omit to browse.
    #[serde(default)]
    pub query: Option<String>,
    /// Keep only tools from this exact source: `wyrd` or an `Mcp` Card name.
    #[serde(default)]
    pub source: Option<String>,
    /// Results per page; default 20, at most 20.
    #[serde(default)]
    pub limit: Option<u32>,
    /// A previous page's `next_cursor`, with the same query and source.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One selected tool as search returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolSummary {
    /// The tool ID to describe or pass to `wyrd.tool`.
    pub tool: String,
    /// What it does, in one line.
    pub summary: String,
    /// `wyrd` for a built-in, or the registered `Mcp` Card name.
    pub source: String,
    /// Read or write.
    pub effect: Effect,
}

/// One page of `wyrd.search_tools` results.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchToolsResponse {
    /// Matches, best first; an empty query lists by ID.
    pub tools: Vec<ToolSummary>,
    /// Pass back as `cursor` with the same query and source for more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Input of `wyrd.describe_tool`: pass `tools` to describe up to 10 selected
/// tools in one call, or `tool` for a single tool (never both).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeToolRequest {
    /// One selected tool ID, as search returns it; mutually exclusive with `tools`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Up to 10 selected tool IDs to describe in one call; mutually exclusive with `tool`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
}

/// Multiple selected tool contracts returned by a batched `wyrd.describe_tool`
/// request.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinitionsResponse {
    /// Exact contracts in request order (deduplicated).
    pub tools: Vec<ToolDefinition>,
}

/// One selected tool's exact contract.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition {
    /// The tool ID.
    pub tool: String,
    /// The complete description.
    pub description: String,
    /// The exact JSON Schema of `arguments`.
    pub input_schema: Value,
    /// The JSON Schema of its result, when it declares one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// `wyrd` for a built-in, or the registered `Mcp` Card name.
    pub source: String,
    /// Read or write.
    pub effect: Effect,
    /// Resource authorization happens at invocation.
    pub authorization: Authorization,
}

/// Input of `wyrd.tool`: one selected tool and its arguments.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InvokeToolRequest {
    /// The selected tool ID; describe it for its argument schema.
    pub tool: String,
    /// The tool's own argument object; `{}` when it takes none.
    pub arguments: Map<String, Value>,
}
