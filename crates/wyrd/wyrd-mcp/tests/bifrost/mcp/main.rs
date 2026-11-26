/// An agent saves, revises and runs saved analytics over `/mcp`.
mod analytics;
mod connectivity;
mod discovery;
mod gateway;
/// An agent manages the tenant's GitHub connection over `/mcp`.
mod github;
mod operators;
mod principals;
mod query;
/// An agent reads its tenant's usage over `/mcp`.
mod usage;
mod verification;
