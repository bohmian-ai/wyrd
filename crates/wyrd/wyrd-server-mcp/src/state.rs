//! Concrete cheaply cloned state for the inbound `/mcp` adapter.

use std::ops::Deref;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use wyrd_server_analytics::AnalyticsState;
use wyrd_server_gateway::GatewayState;
use wyrd_server_github::GithubState;
use wyrd_server_platform::PlatformState;
use wyrd_server_registry::RegistryState;
use wyrd_server_verification::VerificationState;

use crate::Mcp;

/// Shared domain states consumed by the inbound `/mcp` adapter.
///
/// Cloning is one `Arc` reference-count increment.
#[derive(Clone)]
pub struct McpState {
    inner: Arc<McpStateInner>,
    /// Whether the test-support MCP context probe is enabled on this server.
    #[cfg(any(test, feature = "test-support"))]
    mcp_context_probe: bool,
}

impl Deref for McpState {
    type Target = McpStateInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// Process-wide domain states composed once at server startup for `/mcp`.
pub struct McpStateInner {
    /// In-flight `/mcp` tool tracker drained during cooperative shutdown.
    pub mcp: Arc<Mcp>,
    /// Shared registry domain state (Cards and Experiments).
    pub registry: RegistryState,
    /// Shared analytics domain state (Bifrost, queries, saved analytics, usage).
    pub analytics: AnalyticsState,
    /// Shared gateway domain state.
    pub gateway_state: GatewayState,
    /// Shared GitHub domain state.
    pub github_state: GithubState,
    /// Shared verification domain state.
    pub verification_state: VerificationState,
    /// Shared platform domain state (principals, access, operator connections).
    pub platform_state: PlatformState,
    /// Shared cooperative shutdown cancellation token.
    pub shutdown_token: CancellationToken,
}

impl McpState {
    /// Wrap composed domain states in a shared [`McpState`] with any
    /// test-support probes disabled.
    #[must_use]
    pub fn new(inner: McpStateInner) -> Self {
        Self {
            inner: Arc::new(inner),
            #[cfg(any(test, feature = "test-support"))]
            mcp_context_probe: false,
        }
    }

    /// Enable or disable the test-support MCP context probe on this state.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn with_context_probe(mut self, enabled: bool) -> Self {
        self.mcp_context_probe = enabled;
        self
    }

    /// Whether the test-support MCP context probe is active.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub(crate) const fn context_probe_enabled(&self) -> bool {
        self.mcp_context_probe
    }
}
