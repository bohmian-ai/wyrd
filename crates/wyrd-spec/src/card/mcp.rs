//! MCP Card spec.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::card::common::NonSecretValue;

/// How Wyrd reaches a registered external MCP server.
///
/// Closed: Wyrd connects only to independently deployed Streamable HTTP
/// servers and never spawns a local process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    /// MCP Streamable HTTP.
    Http,
}

/// Why a value is not an [`McpUrl`].
#[derive(Debug, thiserror::Error)]
#[error("MCP url {0}")]
pub struct McpUrlError(String);

/// The absolute `http` or `https` endpoint of an external MCP server.
///
/// Carries no userinfo and no fragment, so a Card can never hold a credential
/// in its URL. Whether the destination may be reached (HTTPS in production,
/// screened addresses, operator-allowed private origins) is deployment policy
/// decided when the server connects, not here.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(try_from = "String", into = "String")]
pub struct McpUrl(String);

impl McpUrl {
    /// Parse an authored endpoint.
    ///
    /// # Errors
    /// Returns [`McpUrlError`] for an unparsable or relative URL, a scheme
    /// other than `http`/`https`, a missing host, userinfo, or a fragment.
    pub fn parse(value: &str) -> Result<Self, McpUrlError> {
        let url = Url::parse(value).map_err(|error| McpUrlError(error.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(McpUrlError("must use http or https".to_owned()));
        }
        if url.host().is_none() {
            return Err(McpUrlError("must have a host".to_owned()));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(McpUrlError("must not carry userinfo".to_owned()));
        }
        if url.fragment().is_some() {
            return Err(McpUrlError("must not carry a fragment".to_owned()));
        }
        Ok(Self(url.into()))
    }

    /// Borrow the normalized endpoint.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for McpUrl {
    type Error = McpUrlError;

    /// Validate a wire string through [`McpUrl::parse`].
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<McpUrl> for String {
    /// The endpoint in its normalized serialized form.
    fn from(value: McpUrl) -> Self {
        value.0
    }
}

/// Registration of one external MCP connection.
///
/// Card metadata owns the name and version; the remote server owns its tool
/// schemas, which Wyrd discovers through the protocol and never copies into
/// Cards. An operator `server.toml` registration and a runtime declaration
/// carry this same document. No field holds a credential.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct McpSpec {
    /// MCP description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Transport used to reach the server.
    pub transport: McpTransport,
    /// Streamable HTTP endpoint of the server.
    pub url: McpUrl,
    /// Required scopes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// Free-form details.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, NonSecretValue>,
}

#[cfg(test)]
mod tests {
    use crate::envelope::{CardKind, Spec};

    /// Decode an authored `spec:` body the way registry declaration does.
    fn decode(yaml: &str) -> Result<Spec, String> {
        let value: serde_json::Value = serde_yaml::from_str(yaml).expect("fixture is YAML");
        Spec::from_kind_and_value(&CardKind::Mcp, value).map_err(|error| error.to_string())
    }

    /// The approved connection contract is the whole required body, and it
    /// returns from the registry exactly as authored.
    #[test]
    fn the_approved_connection_document_round_trips() {
        let authored = "transport: http\nurl: https://mlflow.internal.example/mcp\n";

        let spec = decode(authored).expect("the approved document decodes");

        assert_eq!(
            serde_json::to_value(&spec).expect("spec serializes"),
            serde_json::json!({"transport": "http", "url": "https://mlflow.internal.example/mcp"}),
        );
    }

    /// The replaced metadata shape, other transports, and URLs that could carry
    /// a credential or are not an HTTP endpoint never become a registration.
    #[test]
    fn removed_and_unsafe_connection_documents_are_refused() {
        for (case, authored) in [
            ("missing url", "transport: http\n"),
            ("missing transport", "url: https://mcp.example/mcp\n"),
            (
                "replaced server_name",
                "transport: http\nurl: https://mcp.example/mcp\nserver_name: files\n",
            ),
            (
                "replaced tool_refs",
                "transport: http\nurl: https://mcp.example/mcp\ntool_refs: []\n",
            ),
            (
                "stdio transport",
                "transport: stdio\nurl: https://mcp.example/mcp\n",
            ),
            (
                "sse transport",
                "transport: sse\nurl: https://mcp.example/mcp\n",
            ),
            ("relative url", "transport: http\nurl: /mcp\n"),
            (
                "other scheme",
                "transport: http\nurl: ftp://mcp.example/mcp\n",
            ),
            (
                "userinfo",
                "transport: http\nurl: https://user:secret@mcp.example/mcp\n",
            ),
            (
                "fragment",
                "transport: http\nurl: https://mcp.example/mcp#token\n",
            ),
        ] {
            assert!(decode(authored).is_err(), "{case} must be refused");
        }
    }
}
