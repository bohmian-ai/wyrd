/// An agent saves, revises and runs saved analytics over `/mcp`.
mod analytics;
mod connectivity;
mod discovery;
/// An agent records and reads an Experiment trial over `/mcp`.
mod experiments;
/// Wyrd reaches an external MCP server a tenant registered as an `Mcp` Card.
mod external;
mod gateway;
/// An agent manages the tenant's GitHub connection over `/mcp`.
mod github;
mod operators;
mod principals;
mod query;
/// An agent reads its tenant's usage over `/mcp`.
mod usage;
mod verification;
