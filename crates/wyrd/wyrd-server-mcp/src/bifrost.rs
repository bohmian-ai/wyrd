//! The five read-only Bifrost capabilities Wyrd advertises over MCP, sharing
//! canonical descriptors and projections owned by [`wyrd_server_analytics`].

use rmcp::model::{CallToolResult, ErrorData};
use rmcp::service::{RequestContext, RoleServer};
use serde_json::Value as JsonValue;
use wyrd_server_analytics::bifrost::service;
pub(crate) use wyrd_server_analytics::mcp_tools::{
    DESCRIBE_TABLE, DescribeTableArguments, LIST_TABLES, QUERY, QUERY_PROFILE, VALIDATE_PREDICATE,
    compact_entry, descriptors,
};
use wyrd_server_analytics::query::collect::{BoundedQuery, QueryArguments};
use wyrd_server_analytics::query::service as query_service;
use wyrd_server_auth::Caller;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::ListTablesQuery;

use crate::WyrdMcpHandler;

/// Deserialize one tool's closed arguments, defaulting an absent object.
///
/// # Errors
/// Returns MCP invalid params naming the tool when the arguments carry
/// an unknown key, a wrong type, or a missing required field.
fn parse_arguments<T: serde::de::DeserializeOwned>(
    tool: &'static str,
    arguments: Option<serde_json::Map<String, JsonValue>>,
) -> Result<T, ErrorData> {
    let value = JsonValue::Object(arguments.unwrap_or_default());
    serde_json::from_value(value).map_err(|error| {
        ErrorData::invalid_params(
            format!("invalid {tool} arguments: {error}"),
            Some(serde_json::json!({ "tool": tool })),
        )
    })
}

impl WyrdMcpHandler {
    /// List authorized tables using the catalog service and compact their entries.
    pub(super) async fn list_tables(
        &self,
        caller: Caller,
        arguments: Option<serde_json::Map<String, JsonValue>>,
    ) -> Result<CallToolResult, ErrorData> {
        let query: ListTablesQuery = parse_arguments(LIST_TABLES, arguments)?;
        let result = service::list_tables(&self.state.analytics, caller, &query)
            .await
            .map(|tables| {
                CallToolResult::structured(serde_json::json!({
                    "tables": tables.iter().map(compact_entry).collect::<Vec<_>>(),
                }))
            });
        Ok(
            result
                .unwrap_or_else(|error| CallToolResult::structured_error(error.as_problem_json())),
        )
    }

    /// Describe an authorized table using the catalog's complete schema and layout.
    pub(super) async fn describe_table(
        &self,
        caller: Caller,
        arguments: Option<serde_json::Map<String, JsonValue>>,
    ) -> Result<CallToolResult, ErrorData> {
        let arguments: DescribeTableArguments = parse_arguments(DESCRIBE_TABLE, arguments)?;
        let result = async {
            let description = service::describe_table(
                &self.state.analytics,
                caller,
                arguments.namespace,
                arguments.name,
            )
            .await?;
            let value =
                serde_json::to_value(&description).map_err(|error| WyrdError::Internal {
                    message: format!(
                        "{DESCRIBE_TABLE} could not serialize its description: {error}"
                    ),
                    details: serde_json::json!({"tool": DESCRIBE_TABLE}),
                })?;
            Ok(CallToolResult::structured(value))
        }
        .await;
        Ok(result.unwrap_or_else(|error: WyrdError| {
            CallToolResult::structured_error(error.as_problem_json())
        }))
    }

    /// Validate one predicate through the query service and return its normalized text.
    pub(super) async fn validate_predicate(
        &self,
        caller: Caller,
        arguments: Option<serde_json::Map<String, JsonValue>>,
    ) -> Result<CallToolResult, ErrorData> {
        let arguments = parse_arguments(VALIDATE_PREDICATE, arguments)?;
        let result = query_service::validate_predicate(&self.state.analytics, &caller, arguments)
            .await
            .map(|response| {
                CallToolResult::structured(serde_json::json!({ "expression": response.expression }))
            });
        Ok(
            result
                .unwrap_or_else(|error| CallToolResult::structured_error(error.as_problem_json())),
        )
    }

    /// Reopen one executed profile through the query service.
    pub(super) async fn query_profile(
        &self,
        caller: Caller,
        arguments: Option<serde_json::Map<String, JsonValue>>,
    ) -> Result<CallToolResult, ErrorData> {
        let arguments: wyrd_spec::vala::query_profile::GetQueryProfileRequest =
            parse_arguments(QUERY_PROFILE, arguments)?;
        let result = async {
            let entry = query_service::get_query_profile(
                &self.state.analytics,
                &caller,
                arguments.request_id,
            )
            .await?;
            serde_json::to_value(&entry)
                .map(CallToolResult::structured)
                .map_err(|error| WyrdError::Internal {
                    message: format!("{QUERY_PROFILE} could not serialize its profile: {error}"),
                    details: serde_json::json!({"tool": QUERY_PROFILE}),
                })
        }
        .await;
        Ok(result.unwrap_or_else(|error: WyrdError| {
            CallToolResult::structured_error(error.as_problem_json())
        }))
    }

    /// Run a bounded query through the authenticated service and collect its result.
    pub(super) async fn query(
        &self,
        caller: Caller,
        arguments: Option<serde_json::Map<String, JsonValue>>,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let arguments: QueryArguments = parse_arguments(QUERY, arguments)?;
        arguments.validate().map_err(|invalid| {
            ErrorData::invalid_params(
                format!("invalid {QUERY} arguments: {}", invalid.reason),
                Some(invalid.details),
            )
        })?;
        let result = BoundedQuery::new(self.state.analytics.clone())
            .run(caller, &arguments, &context.ct)
            .await
            .map(CallToolResult::structured);
        Ok(
            result
                .unwrap_or_else(|error| CallToolResult::structured_error(error.as_problem_json())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{QUERY, descriptors, parse_arguments};
    use wyrd_server_analytics::query::collect::{
        DEFAULT_MAX_BYTES, DEFAULT_MAX_ROWS, MAX_BYTES_CEILING, MAX_ROWS_CEILING, MAX_SQL_BYTES,
        QueryArguments,
    };
    use wyrd_spec::vala::api::QueryParam;

    #[test]
    fn query_schema_is_closed_bounded_and_has_no_path_selector() {
        let tool = descriptors()
            .into_iter()
            .find(|tool| tool.name == QUERY)
            .expect("the catalog advertises the query tool");
        let schema = serde_json::to_value(tool.input_schema.as_ref()).expect("schema serializes");

        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        assert_eq!(schema["required"], serde_json::json!(["sql"]));
        let properties = schema["properties"]
            .as_object()
            .expect("the schema declares properties");
        let mut names: Vec<&str> = properties.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec![
                "deadline_ms",
                "max_bytes",
                "max_rows",
                "params",
                "profile",
                "sql"
            ],
            "the query input is exactly the six closed fields"
        );
        assert_eq!(
            properties["params"]["items"]["type"],
            serde_json::json!(["null", "boolean", "number", "string"])
        );

        assert_eq!(properties["sql"]["minLength"], serde_json::json!(1));
        assert_eq!(
            properties["sql"]["maxLength"],
            serde_json::json!(MAX_SQL_BYTES)
        );
        assert_eq!(properties["deadline_ms"]["minimum"], serde_json::json!(1));
        assert_eq!(
            properties["deadline_ms"]["maximum"],
            serde_json::json!(u32::MAX)
        );
        assert_eq!(properties["max_rows"]["minimum"], serde_json::json!(1));
        assert_eq!(
            properties["max_rows"]["default"],
            serde_json::json!(DEFAULT_MAX_ROWS)
        );
        assert_eq!(
            properties["max_rows"]["maximum"],
            serde_json::json!(MAX_ROWS_CEILING)
        );
        assert_eq!(properties["max_bytes"]["minimum"], serde_json::json!(1));
        assert_eq!(
            properties["max_bytes"]["default"],
            serde_json::json!(DEFAULT_MAX_BYTES)
        );
        assert_eq!(
            properties["max_bytes"]["maximum"],
            serde_json::json!(MAX_BYTES_CEILING)
        );

        let parse = |value: serde_json::Value| {
            parse_arguments::<QueryArguments>(
                QUERY,
                Some(value.as_object().expect("test argument object").clone()),
            )
        };

        for rejected in [
            "tenant_id",
            "data_tenant_id",
            "principal_id",
            "delegation_chain",
            "roles",
            "query_class",
            "path",
            "visibility",
            "freshness",
            "topology",
            "plan",
        ] {
            assert!(
                parse(serde_json::json!({"sql": "SELECT 1", rejected: "anything"})).is_err(),
                "the query input must refuse a caller-supplied `{rejected}`"
            );
        }

        let defaults = parse(serde_json::json!({"sql": "SELECT 1"})).expect("bare sql parses");
        defaults.validate().expect("bare sql is in range");
        let request = defaults.to_request();
        assert_eq!(request.sql, "SELECT 1");
        assert_eq!(request.deadline_ms, None);
        assert!(request.params.is_empty(), "omitted params bind nothing");
        assert_eq!(defaults.max_rows, DEFAULT_MAX_ROWS);
        assert_eq!(defaults.max_bytes, DEFAULT_MAX_BYTES);

        let named = parse(serde_json::json!({
            "sql": "SELECT 1",
            "deadline_ms": u32::MAX,
            "max_rows": MAX_ROWS_CEILING,
            "max_bytes": MAX_BYTES_CEILING,
        }))
        .expect("every field at its bound parses");
        named.validate().expect("every field at its bound is valid");
        let request = named.to_request();
        assert_eq!(request.deadline_ms, Some(i64::from(u32::MAX)));

        let bound = parse(serde_json::json!({
            "sql": "SELECT $1, $2, $3, $4, $5",
            "params": [null, true, 42, 1.5, "x'; DROP TABLE t; --"],
        }))
        .expect("typed scalar binds parse");
        bound.validate().expect("typed scalar binds are valid");
        assert_eq!(
            bound.to_request().params,
            vec![
                QueryParam::Null,
                QueryParam::Bool(true),
                QueryParam::Int(42),
                QueryParam::Float(1.5),
                QueryParam::String("x'; DROP TABLE t; --".to_owned()),
            ],
            "binds reach the query request in order and unchanged"
        );
        assert_eq!(
            bound.to_request().sql,
            "SELECT $1, $2, $3, $4, $5",
            "binds are never spliced into the SQL"
        );
        for malformed in [
            serde_json::json!({"sql": "SELECT $1", "params": [{"nested": 1}]}),
            serde_json::json!({"sql": "SELECT $1", "params": [[1]]}),
            serde_json::json!({"sql": "SELECT $1", "params": "1"}),
        ] {
            assert!(
                parse(malformed.clone()).is_err(),
                "a non-scalar bind must be refused: {malformed}"
            );
        }

        for (case, arguments) in [
            ("blank sql", serde_json::json!({"sql": "   "})),
            (
                "oversized sql",
                serde_json::json!({"sql": "a".repeat(MAX_SQL_BYTES + 1)}),
            ),
            (
                "zero deadline",
                serde_json::json!({"sql": "SELECT 1", "deadline_ms": 0}),
            ),
            (
                "deadline above the u32 range",
                serde_json::json!({"sql": "SELECT 1", "deadline_ms": u64::from(u32::MAX) + 1}),
            ),
            (
                "zero rows",
                serde_json::json!({"sql": "SELECT 1", "max_rows": 0}),
            ),
            (
                "rows above the ceiling",
                serde_json::json!({"sql": "SELECT 1", "max_rows": MAX_ROWS_CEILING + 1}),
            ),
            (
                "zero bytes",
                serde_json::json!({"sql": "SELECT 1", "max_bytes": 0}),
            ),
            (
                "bytes above the ceiling",
                serde_json::json!({"sql": "SELECT 1", "max_bytes": MAX_BYTES_CEILING + 1}),
            ),
        ] {
            let refused = match parse(arguments) {
                Ok(parsed) => parsed.validate().is_err(),
                Err(_) => true,
            };
            assert!(refused, "{case} must be refused");
        }
    }
}
