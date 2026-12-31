//! Beta capabilities a native Messages caller may enable.

use skald_providers::auth::AnthropicAuth;
use wyrd_spec::gateway::GatewayContractError;

use crate::request::RequestJson;

/// Request header that selects the Messages API version.
const VERSION_HEADER: &str = "anthropic-version";

/// Request header that lists beta capabilities.
const BETA_HEADER: &str = "anthropic-beta";

/// Beta that defines the `context_management` body member.
const CONTEXT_MANAGEMENT: &str = "context-management-2025-06-27";

/// Beta that defines the `updates` value of `thinking.display`.
const THINKING_DISPLAY_UPDATES: &str = "thinking-display-updates-2026-08-18";

/// Every beta the gateway sends to Anthropic, in the order it lists them.
///
/// A set of them is a [`AnthropicBetas`] bit mask, so the list holds at most
/// eight.
const APPROVED: [&str; 6] = [
    "claude-code-20250219",
    "interleaved-thinking-2025-05-14",
    CONTEXT_MANAGEMENT,
    "thinking-token-count-2026-05-13",
    "effort-2025-11-24",
    THINKING_DISPLAY_UPDATES,
];

/// The approved beta capabilities one native Messages call enables.
///
/// Ingress builds it from the caller's headers and body, and the Anthropic
/// binding writes its own header from it, so no caller header text ever
/// reaches the provider. Bit `n` selects `APPROVED[n]`; the default selects
/// none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AnthropicBetas(u8);

impl AnthropicBetas {
    /// Reads the betas of a Messages `body` from the values of its
    /// `anthropic-version` and `anthropic-beta` headers.
    ///
    /// The version may be absent and must otherwise be the one Skald sends.
    /// Beta values are comma-separated, may span several headers, and count
    /// once however often they repeat. A body member only a beta defines
    /// needs that beta; a beta whose member is absent is harmless and kept.
    ///
    /// # Errors
    /// Returns [`GatewayContractError`] naming `anthropic-version` for a
    /// repeated or different version, `anthropic-beta` for a value that is
    /// not approved, and `context_management` or `thinking.display` for a
    /// member sent without its beta.
    pub fn requested<'a>(
        mut versions: impl Iterator<Item = &'a [u8]>,
        betas: impl Iterator<Item = &'a [u8]>,
        body: &RequestJson,
    ) -> Result<Self, GatewayContractError> {
        let version = versions.next();
        if versions.next().is_some()
            || version.is_some_and(|version| version != AnthropicAuth::VERSION.as_bytes())
        {
            return Err(GatewayContractError::new(
                VERSION_HEADER,
                "must appear at most once as 2023-06-01",
            ));
        }
        let mut requested = Self::default();
        for value in betas
            .flat_map(|header| header.split(|byte| *byte == b','))
            .map(<[u8]>::trim_ascii)
            .filter(|value| !value.is_empty())
        {
            let bit = APPROVED
                .iter()
                .position(|approved| approved.as_bytes() == value)
                .ok_or_else(|| {
                    GatewayContractError::new(BETA_HEADER, "names an unsupported beta capability")
                })?;
            requested.0 |= 1 << bit;
        }
        if !requested.contains(CONTEXT_MANAGEMENT)
            && body
                .member("context_management")
                .is_some_and(|member| !member.is_null())
        {
            return Err(GatewayContractError::new(
                "context_management",
                "requires the context-management-2025-06-27 beta",
            ));
        }
        if !requested.contains(THINKING_DISPLAY_UPDATES)
            && body
                .member("thinking")
                .is_some_and(|thinking| thinking["display"] == "updates")
        {
            return Err(GatewayContractError::new(
                "thinking.display",
                "updates requires the thinking-display-updates-2026-08-18 beta",
            ));
        }
        Ok(requested)
    }

    /// Whether `beta` is selected.
    fn contains(self, beta: &str) -> bool {
        self.names().any(|name| name == beta)
    }

    /// Selected betas, in [`APPROVED`] order.
    fn names(self) -> impl Iterator<Item = &'static str> {
        APPROVED
            .into_iter()
            .enumerate()
            .filter(move |(bit, _)| self.0 & (1 << bit) != 0)
            .map(|(_, name)| name)
    }

    /// The `anthropic-beta` value naming the selected betas, or `None` when
    /// none are.
    pub(crate) fn header(self) -> Option<String> {
        (self != Self::default()).then(|| self.names().collect::<Vec<_>>().join(","))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// Reads `betas` headers and `versions` for `body`, returning the header
    /// the provider would receive or the refused field.
    fn requested(versions: &[&str], betas: &[&str], body: Value) -> Result<Option<String>, String> {
        AnthropicBetas::requested(
            versions.iter().map(|value| value.as_bytes()),
            betas.iter().map(|value| value.as_bytes()),
            &RequestJson::from(body),
        )
        .map(AnthropicBetas::header)
        .map_err(|error| error.field)
    }

    /// Approved betas reach the provider once each in a fixed order, however
    /// the caller split or repeated them, and a member a beta defines passes
    /// only with that beta.
    #[test]
    fn betas_are_rebuilt_from_the_approved_list() {
        let managed = json!({"context_management": {"edits": []}});
        let updates = json!({"thinking": {"type": "adaptive", "display": "updates"}});
        assert_eq!(requested(&[], &[], json!({})), Ok(None));
        assert_eq!(requested(&["2023-06-01"], &[" , "], json!({})), Ok(None));
        assert_eq!(
            requested(
                &["2023-06-01"],
                &[
                    "context-management-2025-06-27, claude-code-20250219",
                    "claude-code-20250219"
                ],
                managed.clone(),
            ),
            Ok(Some(
                "claude-code-20250219,context-management-2025-06-27".to_owned()
            ))
        );
        assert_eq!(
            requested(&[], &[THINKING_DISPLAY_UPDATES], updates.clone()),
            Ok(Some(THINKING_DISPLAY_UPDATES.to_owned()))
        );
        let refused = |field: &str| Err(field.to_owned());
        assert_eq!(
            requested(&[], &["effort-2025-11-24"], managed),
            refused("context_management")
        );
        assert_eq!(requested(&[], &[], updates), refused("thinking.display"));
        assert_eq!(
            requested(&[], &["claude-code-20250219,files-api"], json!({})),
            refused(BETA_HEADER)
        );
        assert_eq!(
            requested(&["2024-01-01"], &[], json!({})),
            refused(VERSION_HEADER)
        );
        assert_eq!(
            requested(&["2023-06-01", "2023-06-01"], &[], json!({})),
            refused(VERSION_HEADER)
        );
    }
}
