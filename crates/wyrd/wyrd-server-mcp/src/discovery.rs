//! Compact public MCP discovery: a fixed direct shortlist plus search,
//! describe, read, and write over every other operation.
//!
//! [`operations`] is the process's one authoritative operation catalog: each
//! existing MCP operation descriptor with its effect and the coarse write
//! exposure the caller's token must meet to see it. The advertised direct
//! tools and the four facade tools are two projections of it; both invoke
//! through [`WyrdMcpHandler::invoke_operation`], the existing typed adapters.
//! Search and describe read only this catalog and the caller's verified
//! permissions, never a database, and grant nothing.

use std::sync::{Arc, LazyLock};

use rmcp::model::{CallToolResult, ErrorCode, ErrorData, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};
use skald_tool::discovery::{Catalog, Entry, Search};
use wyrd_runtime::Permission;
use wyrd_spec::discovery::{
    Authorization, DescribeOperationRequest, Effect, InvokeOperationRequest, MAX_ID_BYTES,
    OperationDefinition, OperationSummary, SearchOperationsRequest, SearchOperationsResponse,
};

use super::{
    bifrost, cards, experiments, gateway, github, guide, operators, principals, verification,
};
use wyrd_server_auth::Caller;
use wyrd_server_http::mcp_schema::{schema_of, tool};

/// Wire name of operation search and browse.
pub(super) const SEARCH: &str = "wyrd.search_operations";

/// Wire name of one operation's exact contract.
pub(super) const DESCRIBE: &str = "wyrd.describe_operation";

/// Wire name of read dispatch.
pub(super) const READ: &str = "wyrd.read";

/// Wire name of write dispatch.
pub(super) const WRITE: &str = "wyrd.write";

/// The operations advertised as direct tools, in advertised order.
pub(super) const DIRECT: [&str; 7] = [
    guide::GUIDE,
    cards::LIST,
    cards::GET,
    bifrost::LIST_TABLES,
    bifrost::DESCRIBE_TABLE,
    bifrost::QUERY,
    verification::GET_EXECUTION,
];

/// Who may see one operation.
pub(super) struct Operation {
    /// The existing operation descriptor.
    pub(super) tool: Tool,
    /// The coarse exposure rule.
    exposure: Exposure,
}

/// The coarse rule that shows an operation to a caller.
enum Exposure {
    /// Every authenticated caller.
    Read,
    /// A write shown when `admits` holds; `scopes` describes the rule as
    /// alternatives of required MCP scopes.
    Write {
        /// The predicate over the verified token.
        admits: fn(&Caller) -> bool,
        /// Scope alternatives the predicate checks.
        scopes: &'static [&'static [&'static str]],
    },
    /// A gateway change shown to a caller holding exactly `permission`.
    Gateway {
        /// The permission the operation enforces.
        permission: Permission,
        /// Its scope name.
        scope: &'static str,
    },
}

impl Operation {
    /// Whether `caller` may see this operation.
    pub(super) fn visible(&self, caller: &Caller) -> bool {
        match &self.exposure {
            Exposure::Read => true,
            Exposure::Write { admits, .. } => admits(caller),
            Exposure::Gateway { permission, .. } => {
                caller.principal.effective_permissions.contains(permission)
            }
        }
    }

    /// Read or write.
    fn effect(&self) -> Effect {
        match self.exposure {
            Exposure::Read => Effect::Read,
            _ => Effect::Write,
        }
    }

    /// The scope alternatives describe reports.
    fn scopes(&self) -> Vec<Vec<String>> {
        match &self.exposure {
            Exposure::Read => Vec::new(),
            Exposure::Write { scopes, .. } => scopes
                .iter()
                .map(|all| all.iter().map(|&scope| scope.to_owned()).collect())
                .collect(),
            Exposure::Gateway { scope, .. } => vec![vec![(*scope).to_owned()]],
        }
    }
}

/// Writes a workspace over its plan's seats keeps, as the HTTP surface's
/// `STILL_AVAILABLE` keeps their routes: ending accepted work, cleanup, and
/// keeping access and secrets under control.
const STILL_AVAILABLE: &[&str] = &[
    wyrd_server_registry::mcp_tools::experiments::END,
    gateway::DELETE_CREDENTIAL,
    gateway::DELETE_DEPLOYMENT,
    gateway::DELETE_FALLBACK,
    gateway::DELETE_GOVERNANCE,
    gateway::REVOKE_CREDENTIAL,
    github::DISCONNECT,
    operators::DISABLE,
    principals::ADD_GROUP_MEMBER,
    principals::BIND,
    principals::CREATE_GROUP,
    principals::DELETE_GROUP,
    principals::DELETE_ROLE,
    principals::PUT_ROLE,
    principals::REMOVE_GROUP_MEMBER,
    principals::REVOKE_CREDENTIAL,
    principals::SET_WORKLOAD_RESTRICTION,
    principals::UNBIND,
    verification::CANCEL,
    verification::DECIDE_APPROVAL,
];

/// Whether operation `name` is a normal write, refused to a workspace over its
/// plan's seats; every write is unless [`STILL_AVAILABLE`] names it.
pub(super) fn needs_seats(name: &str) -> bool {
    operations()
        .get(name)
        .is_some_and(|(entry, _)| entry.effect == Effect::Write)
        && !STILL_AVAILABLE.contains(&name)
}

/// The tool that invokes operation `name` of `effect`.
fn invoke_with(name: &str, effect: Effect) -> &'static str {
    match (DIRECT.iter().find(|&&direct| direct == name), effect) {
        (Some(direct), _) => direct,
        (None, Effect::Read) => READ,
        (None, Effect::Write) => WRITE,
    }
}

/// Every existing MCP operation, built once per process.
///
/// # Panics
/// Panics at first use when two operations share an ID, which a unit test
/// rules out.
pub(super) fn operations() -> &'static Catalog<Operation> {
    static CATALOG: LazyLock<Catalog<Operation>> = LazyLock::new(|| {
        let write = |tools: Vec<Tool>,
                     admits: fn(&Caller) -> bool,
                     scopes: &'static [&'static [&'static str]]| {
            tools.into_iter().map(move |tool| Operation {
                tool,
                exposure: Exposure::Write { admits, scopes },
            })
        };
        let read = |tools: Vec<Tool>| {
            tools.into_iter().map(|tool| Operation {
                tool,
                exposure: Exposure::Read,
            })
        };
        let gateway = gateway::gated().into_iter().map(|(tool, permission)| {
            let scope = if permission == Permission::gateway_read() {
                None
            } else if permission == Permission::gateway_delete() {
                Some("gateway:delete")
            } else {
                Some("gateway:write")
            };
            Operation {
                tool,
                exposure: match scope {
                    None => Exposure::Read,
                    Some(scope) => Exposure::Gateway { permission, scope },
                },
            }
        });
        let all = read(bifrost::descriptors())
            .chain(read(principals::descriptors_unscoped()))
            .chain(read(cards::descriptors()))
            .chain(read(verification::descriptors_unscoped()))
            .chain(read(experiments::descriptors_unscoped()))
            .chain(read(operators::descriptors_unscoped()))
            .chain(read(github::descriptors_unscoped()))
            .chain(read(super::analytics::descriptors()))
            .chain(read(super::usage::descriptors()))
            .chain(read(vec![guide::descriptor()]))
            .chain(write(
                principals::write_descriptors(),
                principals::may_administer,
                &[&["service_accounts:write"], &["personal_credentials:write"]],
            ))
            .chain(write(
                principals::admin_descriptors(),
                principals::may_administer_tenant,
                &[&["*"]],
            ))
            .chain(write(
                verification::write_descriptors(),
                verification::may_run_verifiers,
                &[&["verifier:run"]],
            ))
            .chain(write(
                github::review_descriptors(),
                verification::may_run_verifiers,
                &[&["verifier:run"]],
            ))
            .chain(write(
                verification::approve_descriptors(),
                verification::may_approve,
                &[&["verifier:approve"]],
            ))
            .chain(write(
                experiments::write_descriptors(),
                experiments::may_record,
                &[&["cards:write"]],
            ))
            .chain(write(
                operators::write_descriptors(),
                operators::may_manage,
                &[&["connections:write"]],
            ))
            .chain(write(
                github::write_descriptors(),
                github::may_manage,
                &[&["github_connections:write"]],
            ))
            .chain(gateway);
        Catalog::new(all.map(|operation| {
            let name = operation.tool.name.to_string();
            let entry = Entry {
                group: name
                    .split_once('.')
                    .map_or(&*name, |(group, _)| group)
                    .to_owned(),
                summary: operation.tool.title.clone().unwrap_or_else(|| {
                    operation
                        .tool
                        .description
                        .clone()
                        .unwrap_or_default()
                        .into_owned()
                }),
                effect: operation.effect(),
                input_schema: Value::Object((*operation.tool.input_schema).clone()),
                id: name,
            };
            (entry, operation)
        }))
        .unwrap_or_else(|duplicate| panic!("two MCP operations are both named {duplicate}"))
    });
    &CATALOG
}

/// The descriptors `caller` is shown: the direct shortlist, search,
/// describe, read, and write when any write is visible.
pub(super) fn advertised(caller: Option<&Caller>) -> Vec<Tool> {
    let catalog = operations();
    let mut tools: Vec<Tool> = DIRECT
        .iter()
        .filter_map(|name| catalog.get(name).map(|(_, op)| op.tool.clone()))
        .collect();
    tools.extend([search_tool(), describe_tool(), dispatch_tool(Effect::Read)]);
    if let Some(caller) = caller
        && catalog
            .iter()
            .any(|(entry, op)| entry.effect == Effect::Write && op.visible(caller))
    {
        tools.push(dispatch_tool(Effect::Write));
    }
    tools
}

/// The descriptor `name` names among every tool this server may advertise.
pub(super) fn descriptor(name: &str) -> Option<Tool> {
    match name {
        SEARCH => Some(search_tool()),
        DESCRIBE => Some(describe_tool()),
        READ => Some(dispatch_tool(Effect::Read)),
        WRITE => Some(dispatch_tool(Effect::Write)),
        _ => DIRECT
            .contains(&name)
            .then(|| operations().get(name).map(|(_, op)| op.tool.clone()))
            .flatten(),
    }
}

/// `wyrd.search_operations`.
fn search_tool() -> Tool {
    tool::<SearchOperationsRequest, SearchOperationsResponse>(
        SEARCH,
        "Search Wyrd operations",
        "Search or browse the Wyrd MCP operations this caller may use, beyond the direct tools: \
         concise operation, summary, namespace, effect, and invoke_with records, best match \
         first, no schemas. Omit query to browse by ID; filter by exact namespace (such as \
         gateway, verification, principals, experiments) or effect (read or write); limit \
         defaults to 5, at most 20; pass next_cursor back as cursor with the same query and \
         filters to continue. Next, call wyrd.describe_operation for the exact schema, then the \
         tool named by invoke_with. Grants no permission.",
        true,
    )
}

/// `wyrd.describe_operation`.
fn describe_tool() -> Tool {
    tool::<DescribeOperationRequest, OperationDefinition>(
        DESCRIBE,
        "Describe a Wyrd operation",
        "Return one operation's exact contract: description, input_schema for its arguments, \
         output_schema when declared, annotations, effect, invoke_with, and the MCP scope \
         alternatives (any one list suffices; empty means no extra MCP scope). Resource \
         authorization is evaluated on call. Grants no permission.",
        true,
    )
}

/// `wyrd.read` or `wyrd.write`.
fn dispatch_tool(effect: Effect) -> Tool {
    let (name, title, description) = match effect {
        Effect::Read => (
            READ,
            "Run a Wyrd read operation",
            "Run one read operation found with wyrd.search_operations: pass its ID as operation \
             and an arguments object matching its wyrd.describe_operation input_schema ({} when \
             it takes none). Returns that operation's own result or error. Writes are refused.",
        ),
        Effect::Write => (
            WRITE,
            "Run a Wyrd write operation",
            "Run one write operation found with wyrd.search_operations: pass its ID as operation \
             and an arguments object matching its wyrd.describe_operation input_schema. The \
             operation authorizes its exact target with this caller's scopes and returns its \
             own result or error. Reads are refused. Approving this tool approves every \
             mutation this credential may make.",
        ),
    };
    let mut annotations = ToolAnnotations::default().read_only(effect == Effect::Read);
    if effect == Effect::Write {
        annotations.destructive_hint = Some(true);
        annotations.idempotent_hint = Some(false);
        annotations.open_world_hint = Some(true);
    }
    Tool::new(name, description, schema_of::<InvokeOperationRequest>())
        .with_title(title)
        .annotate(annotations)
}

/// An invalid-parameter refusal carrying `reason`.
pub(super) fn invalid(reason: &str, message: String) -> ErrorData {
    ErrorData::new(
        ErrorCode::INVALID_PARAMS,
        message,
        Some(json!({ "reason": reason })),
    )
}

/// The refusal of an operation that is not in `caller`'s catalog.
fn unavailable(operation: &str) -> ErrorData {
    invalid(
        "operation_unavailable",
        format!(
            "operation {operation} is not available to this caller; use wyrd.search_operations \
             to find available operations"
        ),
    )
}

/// Decode a facade's closed arguments.
///
/// # Errors
/// Returns `invalid_arguments` when the object does not match.
pub(super) fn decode<T: serde::de::DeserializeOwned>(
    tool: &str,
    arguments: Option<Map<String, Value>>,
) -> Result<T, ErrorData> {
    serde_json::from_value(Value::Object(arguments.unwrap_or_default())).map_err(|error| {
        invalid(
            "invalid_arguments",
            format!("{tool} arguments are invalid: {error}"),
        )
    })
}

/// Search the operations `caller` may see.
///
/// # Errors
/// Returns `invalid_arguments` or `invalid_search` refusals.
pub(super) fn search(
    caller: &Caller,
    arguments: Option<Map<String, Value>>,
) -> Result<CallToolResult, ErrorData> {
    let request: SearchOperationsRequest = decode(SEARCH, arguments)?;
    let page = operations()
        .search(
            &Search {
                query: request.query.as_deref(),
                group: request.namespace.as_deref(),
                effect: request.effect,
                limit: request.limit,
                cursor: request.cursor.as_deref(),
            },
            |op| op.visible(caller),
        )
        .map_err(|error| invalid("invalid_search", error.to_string()))?;
    let response = SearchOperationsResponse {
        operations: page
            .items
            .into_iter()
            .map(|(entry, _)| OperationSummary {
                operation: entry.id.clone(),
                summary: entry.summary.clone(),
                namespace: entry.group.clone(),
                effect: entry.effect,
                invoke_with: invoke_with(&entry.id, entry.effect).to_owned(),
            })
            .collect(),
        next_cursor: page.next_cursor,
    };
    Ok(CallToolResult::structured(json!(response)))
}

/// Describe one operation `caller` may see.
///
/// # Errors
/// Returns `invalid_arguments` or `operation_unavailable` refusals.
pub(super) fn describe(
    caller: &Caller,
    arguments: Option<Map<String, Value>>,
) -> Result<CallToolResult, ErrorData> {
    let request: DescribeOperationRequest = decode(DESCRIBE, arguments)?;
    let (entry, op) = visible(caller, &request.operation)?;
    let definition = OperationDefinition {
        operation: entry.id.clone(),
        title: op.tool.title.clone(),
        description: op.tool.description.clone().unwrap_or_default().into_owned(),
        input_schema: (*op.tool.input_schema).clone(),
        output_schema: op.tool.output_schema.as_deref().cloned(),
        annotations: op
            .tool
            .annotations
            .as_ref()
            .map(|annotations| json!(annotations)),
        effect: entry.effect,
        invoke_with: invoke_with(&entry.id, entry.effect).to_owned(),
        scopes: op.scopes(),
        authorization: Authorization::EvaluatedOnCall,
    };
    Ok(CallToolResult::structured(json!(definition)))
}

/// The catalogued operation `operation` when `caller` may see it.
fn visible<'a>(caller: &Caller, operation: &str) -> Result<(&'a Entry, &'a Operation), ErrorData> {
    if operation.len() > MAX_ID_BYTES {
        return Err(unavailable("(over-long ID)"));
    }
    operations()
        .get(operation)
        .filter(|(_, op)| op.visible(caller))
        .ok_or_else(|| unavailable(operation))
}

/// Resolve and validate a read or write envelope for `caller`, returning the
/// operation ID and its arguments.
///
/// # Errors
/// Returns `invalid_arguments` for a malformed envelope or arguments that do
/// not match the operation's schema, `operation_unavailable` for an unknown
/// or hidden operation, and `wrong_effect` for a write through `wyrd.read`
/// or a read through `wyrd.write`.
pub(super) fn envelope(
    tool: &str,
    effect: Effect,
    caller: &Caller,
    arguments: Option<Map<String, Value>>,
) -> Result<(Arc<str>, Map<String, Value>), ErrorData> {
    let request: InvokeOperationRequest = decode(tool, arguments)?;
    let (entry, _) = visible(caller, &request.operation)?;
    if entry.effect != effect {
        return Err(invalid(
            "wrong_effect",
            format!(
                "{} is a {} operation; call it with {}",
                entry.id,
                entry.effect.as_str(),
                invoke_with(&entry.id, entry.effect)
            ),
        ));
    }
    let arguments = Value::Object(request.arguments);
    operations()
        .validate(&entry.id, &arguments)
        .map_err(|reason| invalid("invalid_arguments", reason))?;
    let Value::Object(arguments) = arguments else {
        unreachable!("the envelope's arguments are an object");
    };
    Ok((Arc::from(entry.id.as_str()), arguments))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wyrd_spec::discovery::Effect;

    use super::{DIRECT, operations};

    /// Every operation compiles its argument schema and accepts a facade
    /// envelope's object root; the direct shortlist is catalogued; no
    /// facade or probe is an operation.
    ///
    /// # Panics
    /// Panics when an operation's schema does not compile, a direct tool is
    /// missing, or a facade name is catalogued.
    #[test]
    fn every_operation_schema_compiles_and_the_shortlist_is_catalogued() {
        let catalog = operations();
        for (entry, op) in catalog.iter() {
            let refusal = catalog.validate(&entry.id, &json!(null)).expect_err("null");
            assert!(
                !refusal.contains("does not compile"),
                "{}: {refusal}",
                entry.id
            );
            assert_eq!(
                entry.effect == Effect::Read,
                op.tool
                    .annotations
                    .as_ref()
                    .and_then(|a| a.read_only_hint)
                    .unwrap_or(false),
                "{} effect matches its annotation",
                entry.id
            );
        }
        for name in DIRECT {
            assert!(catalog.get(name).is_some(), "{name}");
        }
        for name in super::STILL_AVAILABLE {
            let kept = catalog.get(name).map(|(entry, _)| entry.effect);
            assert_eq!(kept, Some(Effect::Write), "{name}");
        }
        for name in [super::SEARCH, super::DESCRIBE, super::READ, super::WRITE] {
            assert!(catalog.get(name).is_none(), "{name}");
        }
        assert!(catalog.get("test.context").is_none());
        assert!(catalog.len() > 60, "{}", catalog.len());
    }
}
