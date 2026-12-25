//! Typed side-effect templates dispatched after a failed verification.
//!
//! A binding declares [`Reaction`]s; delivery executes the resolved
//! [`OperatorAction`]. Both name their credential authority by a tenant-scoped
//! connection name, never a secret or an environment variable. Text, URL,
//! header, and JSON-body templates may reference only the fields of the bounded
//! [`OperatorFailureContext`] through `{{field}}` placeholders; declaration
//! rejects any other field through [`Reaction::validate`] and
//! [`NotifyChannel::validate`].

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::card::verifier::{InputSlot, VerifierSpec};
use crate::error::WyrdError;
use crate::ids::{
    BindingId, CardUid, ConnectionName, DestinationName, ExecutionId, GroupId, OperatorDispatchId,
    VerificationResultId,
};
use crate::operator_connection::{
    HttpAuthScheme, HttpsOrigin, OperatorConnectionConfig, OperatorProvider,
};
use crate::verification::VerificationVerdict;

/// Server ceiling on one external delivery attempt, in seconds.
///
/// An authored `timeout_seconds` is clipped to this value; an author cannot raise it.
pub const MAX_ATTEMPT_SECONDS: u32 = 30;

/// Maximum length, in characters, of the failure-context result summary.
pub const MAX_SUMMARY_CHARS: usize = 512;

/// Authored request headers the server owns and a reaction may never set.
///
/// Compared case-insensitively. `Idempotency-Key` carries the dispatch ID and
/// the rest are transport or credential headers.
pub const FORBIDDEN_HTTP_HEADERS: [&str; 6] = [
    "authorization",
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "idempotency-key",
];

/// One authored entry of a binding's `on_failure` or `on_verdict_change` list.
///
/// Each reaction is dispatched independently. A `destination` reaction names a
/// workspace destination, whose connection, routing, and default message live
/// outside the Card; an `http` reaction carries its complete request inline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reaction {
    /// Send a message through a workspace notification destination.
    Destination(DestinationReaction),
    /// Perform an HTTP request.
    Http(HttpAction),
}

/// A binding's use of one workspace notification destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DestinationReaction {
    /// Name of the workspace destination.
    pub destination: DestinationName,
    /// Message template used instead of the destination's default: the Slack
    /// text or the PagerDuty summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Reaction {
    /// Validate the parts of this reaction the Card itself carries.
    ///
    /// An `http` reaction is validated whole. A `destination` reaction has
    /// only its message override checked here; the server validates the
    /// stored destination it resolves to with [`NotifyChannel::validate`].
    ///
    /// # Errors
    /// Returns [`WyrdError::SpecInvalidOperator`] naming `field` and the first
    /// violation found.
    pub fn validate(&self, field: &str, verifier: Option<&VerifierSpec>) -> Result<(), WyrdError> {
        match self {
            Self::Destination(reaction) => match reaction.message.as_deref() {
                Some(message) => check_template(field, ".message", message, verifier),
                None => Ok(()),
            },
            Self::Http(action) => action.validate(field, verifier),
        }
    }
}

/// The resolved, non-secret action one dispatch delivers.
///
/// Frozen when the dispatch is created, so later destination edits never
/// change a pending delivery or its retries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorAction {
    /// Send a typed notification.
    Notify {
        /// Notification target and payload.
        channel: NotifyChannel,
    },
    /// Perform an HTTP request.
    Http(HttpAction),
}

impl OperatorAction {
    /// The provider and name of the connection this action's credential
    /// authority names, or `None` for unauthenticated HTTP.
    #[must_use]
    pub fn connection(&self) -> Option<(OperatorProvider, &ConnectionName)> {
        match self {
            Self::Notify { channel } => Some(channel.connection()),
            Self::Http(action) => action.connection(),
        }
    }

    /// Whether the stored connection authority `config` authorizes this
    /// action.
    ///
    /// The one compatibility predicate declaration and every delivery attempt
    /// share. Slack and PagerDuty need only the matching provider; an
    /// authenticated HTTP action defers to [`HttpAction::matches_authority`].
    #[must_use]
    pub fn matches_authority(&self, config: &OperatorConnectionConfig) -> bool {
        match self {
            Self::Notify { channel } => channel.connection().0 == config.provider(),
            Self::Http(action) => action.matches_authority(config),
        }
    }
}

/// One HTTP request sent when a verification reaction fires.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct HttpAction {
    /// Optional human-readable purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// HTTP method.
    pub method: HttpMethod,
    /// URL template; its origin is literal and `{{field}}` placeholders may
    /// appear only in the path and query. A template beginning with `/` is
    /// path-only and is sent to the origin stored on the `auth` connection,
    /// read at each attempt; it requires `auth`.
    pub url: String,
    /// Optional request headers; values are templates.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Optional structured JSON body; string values are templates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    /// Credential authority; omitted for an unauthenticated request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<HttpAuth>,
    /// Optional request timeout, clipped to [`MAX_ATTEMPT_SECONDS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    /// Optional expected response status; any 2xx is accepted when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_status: Option<u16>,
    /// Optional execution limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<OperatorBudget>,
}

impl HttpAction {
    /// Validate the connection-independent shape of this request.
    ///
    /// Checks every `{{field}}` template against the closed failure-context
    /// field set; with `verifier`, a field that Verifier cannot supply is
    /// refused too. It also requires a literal `https` (or loopback `http`)
    /// URL origin with templates confined to its path and query, or a
    /// `/`-prefixed path-only URL whose origin comes from the named `auth`
    /// connection at delivery, refuses server-owned headers, and refuses a
    /// custom auth header that is itself forbidden. Connection existence and
    /// authority are checked by the server, which owns the tenant's
    /// connections.
    ///
    /// # Errors
    /// Returns [`WyrdError::SpecInvalidOperator`] naming `field` and the first
    /// violation found, including a path-only URL without a named connection.
    pub fn validate(&self, field: &str, verifier: Option<&VerifierSpec>) -> Result<(), WyrdError> {
        let invalid = |at: &str, reason: String| invalid_operator(field, at, reason);
        let template = |at: &str, value: &str| check_template(field, at, value, verifier);
        template(".url", &self.url)?;
        if !self.url.starts_with('/') {
            operator_url_origin(&self.url).map_err(|reason| invalid(".url", reason))?;
        } else if self.auth.is_none() {
            return Err(invalid(
                ".url",
                "a path-only URL requires auth naming an http connection".to_owned(),
            ));
        }
        for (name, value) in &self.headers {
            let at = format!(".headers.{name}");
            check_header_name(name).map_err(|reason| invalid(&at, reason))?;
            template(&at, value)?;
        }
        if let Some(HttpAuth::Header { name, .. }) = &self.auth {
            check_header_name(name).map_err(|reason| invalid(".auth.name", reason))?;
            if self.headers.keys().any(|h| h.eq_ignore_ascii_case(name)) {
                return Err(invalid(
                    ".auth.name",
                    format!("header {name} is also authored in headers"),
                ));
            }
        }
        if let Some(body) = &self.body {
            check_body_templates(body, &|name| {
                field_applies(name, verifier).then(String::new)
            })
            .map_err(|reason| invalid(".body", reason))?;
        }
        match self.expect_status {
            Some(status) if !(100..=599).contains(&status) => Err(invalid(
                ".expect_status",
                format!("{status} is not an HTTP status"),
            )),
            _ => Ok(()),
        }
    }

    /// The `http` connection this request authenticates with, or `None` when
    /// it is unauthenticated.
    #[must_use]
    pub fn connection(&self) -> Option<(OperatorProvider, &ConnectionName)> {
        self.auth
            .as_ref()
            .map(|auth| (OperatorProvider::Http, auth.connection()))
    }

    /// Whether the stored connection authority `config` authorizes this
    /// request's credential.
    ///
    /// The literal URL origin must equal the connection origin (a path-only
    /// URL takes the connection origin and so always agrees) and the auth
    /// scheme (and custom header name, case-insensitively) must equal the
    /// stored scheme. An unauthenticated request names no connection and
    /// matches none.
    #[must_use]
    pub fn matches_authority(&self, config: &OperatorConnectionConfig) -> bool {
        let (
            Some(auth),
            OperatorConnectionConfig::Http {
                origin,
                auth: scheme,
            },
        ) = (&self.auth, config)
        else {
            return false;
        };
        let same_scheme = match (auth, scheme) {
            (HttpAuth::Bearer { .. }, HttpAuthScheme::Bearer)
            | (HttpAuth::Basic { .. }, HttpAuthScheme::Basic) => true,
            (HttpAuth::Header { name, .. }, HttpAuthScheme::Header { name: stored }) => {
                name.eq_ignore_ascii_case(stored)
            }
            _ => false,
        };
        same_scheme
            && (self.url.starts_with('/')
                || operator_url_origin(&self.url).is_ok_and(|url| url == *origin))
    }
}

/// Typed notification target: a connection, non-secret routing, and message
/// templates.
///
/// A workspace destination stores one as its configuration; a dispatch freezes
/// the effective one, with any binding message override applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NotifyChannel {
    /// PagerDuty Events API v2 trigger through a tenant Global Integration key.
    PagerDuty {
        /// Name of the tenant's `pager_duty` connection.
        connection: ConnectionName,
        /// Route sent as `payload.custom_details.wyrd_route` for PagerDuty
        /// Service Routes.
        route: String,
        /// PagerDuty event severity.
        severity: PagerDutySeverity,
        /// Event summary template.
        summary: String,
        /// Optional de-duplication key template; the dispatch ID when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dedup_key: Option<String>,
    },
    /// Slack `chat.postMessage` through a tenant workspace bot token.
    Slack {
        /// Name of the tenant's `slack` connection.
        connection: ConnectionName,
        /// Slack conversation ID the app may post in.
        channel_id: String,
        /// Message text template.
        text: String,
    },
}

impl NotifyChannel {
    /// The provider and connection name this target sends through.
    #[must_use]
    pub const fn connection(&self) -> (OperatorProvider, &ConnectionName) {
        match self {
            Self::Slack { connection, .. } => (OperatorProvider::Slack, connection),
            Self::PagerDuty { connection, .. } => (OperatorProvider::PagerDuty, connection),
        }
    }

    /// Validate this target's routing and templates.
    ///
    /// With `verifier`, a template field that Verifier cannot supply is
    /// refused. With `message`, that override is checked in place of the
    /// default message, exactly as delivery would use it.
    ///
    /// # Errors
    /// Returns [`WyrdError::SpecInvalidOperator`] naming `field` when the
    /// Slack channel or PagerDuty route is blank, or a template is malformed
    /// or uses an unknown or inapplicable field.
    pub fn validate(
        &self,
        field: &str,
        verifier: Option<&VerifierSpec>,
        message: Option<&str>,
    ) -> Result<(), WyrdError> {
        let (routing_at, routing, message_at, default) = match self {
            Self::Slack {
                channel_id, text, ..
            } => (".channel_id", channel_id, ".text", text),
            Self::PagerDuty { route, summary, .. } => (".route", route, ".summary", summary),
        };
        if routing.trim().is_empty() {
            return Err(invalid_operator(
                field,
                routing_at,
                "must not be empty".to_owned(),
            ));
        }
        check_template(field, message_at, message.unwrap_or(default), verifier)?;
        match self {
            Self::PagerDuty {
                dedup_key: Some(key),
                ..
            } => check_template(field, ".dedup_key", key, verifier),
            _ => Ok(()),
        }
    }
}

/// PagerDuty Events API v2 severities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PagerDutySeverity {
    /// critical.
    Critical,
    /// error.
    Error,
    /// warning.
    Warning,
    /// info.
    Info,
}

/// HTTP methods supported by an HTTP reaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum HttpMethod {
    /// GET.
    Get,
    /// POST.
    Post,
    /// PUT.
    Put,
    /// PATCH.
    Patch,
    /// DELETE.
    Delete,
}

/// Credential authority of an HTTP action, bound to a tenant `http` connection.
///
/// The scheme and custom header name must equal the named connection's stored
/// authority at registration and before every attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "scheme", rename_all = "snake_case", deny_unknown_fields)]
pub enum HttpAuth {
    /// `Authorization: Bearer` from the connection's token.
    Bearer {
        /// Name of the tenant's `http` connection.
        connection: ConnectionName,
    },
    /// `Authorization: Basic` from the connection's username and password.
    Basic {
        /// Name of the tenant's `http` connection.
        connection: ConnectionName,
    },
    /// A custom header carrying the connection's value.
    Header {
        /// Header name, compared case-insensitively with the connection's.
        name: String,
        /// Name of the tenant's `http` connection.
        connection: ConnectionName,
    },
}

impl HttpAuth {
    /// The connection this auth binding names.
    #[must_use]
    pub const fn connection(&self) -> &ConnectionName {
        match self {
            Self::Bearer { connection }
            | Self::Basic { connection }
            | Self::Header { connection, .. } => connection,
        }
    }
}

/// HTTP reaction execution limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OperatorBudget {
    /// Maximum wall-clock runtime in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wall_seconds: Option<u32>,
    /// Maximum tool calls allowed during invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_calls: Option<u32>,
}

/// The bounded, immutable context every reaction renders from.
///
/// Frozen on the dispatch row when a failed binding-created run, or a group
/// execution whose verdict changed, settles, so every retry renders the same
/// payload. It carries identities, the verdict,
/// completion time, and a bounded summary only: no verification context, media, Drift
/// feature rows, result detail, or secret material. Template placeholder names
/// are exactly [`OperatorFailureContext::FIELDS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct OperatorFailureContext {
    /// The dispatch being delivered.
    pub dispatch_id: OperatorDispatchId,
    /// The failed execution.
    pub execution_id: ExecutionId,
    /// The execution's canonical result.
    pub result_id: VerificationResultId,
    /// The binding that configured this reaction.
    pub binding_id: BindingId,
    /// Exact Verifier Card UID.
    pub verifier_card_uid: CardUid,
    /// Exact Verifier identity as canonical `Kind/name@version` text.
    pub verifier_ref: String,
    /// Exact subject Card UID.
    pub subject_uid: CardUid,
    /// Exact subject identity as canonical `Kind/name@version` text.
    pub subject_ref: String,
    /// `failed` for an `on_failure` dispatch; the new verdict of a group
    /// `on_verdict_change` dispatch.
    pub verdict: VerificationVerdict,
    /// When the execution settled.
    pub completed_at: DateTime<Utc>,
    /// Bounded human-readable result summary.
    pub summary: String,
    /// Counts of the Verifier's one drift check, when it has exactly one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<DriftCounts>,
    /// The verdict change of a group execution's `on_verdict_change` dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupChange>,
}

/// The settled group verdict change one `on_verdict_change` dispatch reacts
/// to: the group and the preceding settled group result it differs from.
///
/// Templates reach it as `group.*` fields, which apply only to a group
/// Verifier, one with source inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GroupChange {
    /// The judged group.
    pub group_id: GroupId,
    /// The preceding settled group result.
    pub previous_result_id: VerificationResultId,
    /// That result's verdict.
    pub previous_verdict: VerificationVerdict,
}

impl GroupChange {
    /// The rendered value of one `group.*` field, or `None` when unknown.
    fn field(&self, name: &str) -> Option<String> {
        Some(match name {
            "group.group_id" => self.group_id.to_string(),
            "group.previous_result_id" => self.previous_result_id.to_string(),
            "group.previous_verdict" => <&'static str>::from(self.previous_verdict).to_owned(),
            _ => return None,
        })
    }
}

/// Count-only numbers of a failed execution's one drift check.
///
/// Frozen into the failure context beside `summary` and derived from the same
/// result, so the two never disagree. Carries counts only: no feature names
/// or rows. Templates reach them as `drift.*` fields, which apply only to a
/// Verifier with exactly one drift check; counts of several checks are never
/// combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DriftCounts {
    /// Features whose own verdict is `drift`.
    pub drifted_features: u32,
    /// Features scored in the report.
    pub total_features: u32,
}

impl DriftCounts {
    /// The rendered value of one `drift.*` field, or `None` when unknown.
    fn field(self, name: &str) -> Option<u32> {
        match name {
            "drift.drifted_features" => Some(self.drifted_features),
            "drift.total_features" => Some(self.total_features),
            _ => None,
        }
    }
}

/// Whether template field `name` may be used by a reaction bound to
/// `verifier`; every known field applies when no Verifier is known (`None`).
///
/// `drift.*` fields apply only to a Verifier with exactly one drift check, so
/// counts are never guessed across several checks; `group.*` fields apply
/// only to a group Verifier, whose bindings react to verdict changes.
fn field_applies(name: &str, verifier: Option<&VerifierSpec>) -> bool {
    if name.starts_with("drift.") {
        return verifier.is_none_or(|spec| spec.drift_checks().count() == 1);
    }
    if name.starts_with("group.") {
        return verifier.is_none_or(|spec| {
            spec.inputs
                .values()
                .any(|slot| matches!(slot, InputSlot::Source(_)))
        });
    }
    true
}

impl OperatorFailureContext {
    /// Every placeholder name a template may reference.
    pub const FIELDS: [&'static str; 16] = [
        "dispatch_id",
        "execution_id",
        "result_id",
        "binding_id",
        "verifier_card_uid",
        "verifier_ref",
        "subject_uid",
        "subject_ref",
        "verdict",
        "completed_at",
        "summary",
        "drift.drifted_features",
        "drift.total_features",
        "group.group_id",
        "group.previous_result_id",
        "group.previous_verdict",
    ];

    /// The rendered value of one placeholder, or `None` for an unknown name
    /// or a kind-specific field of another Verifier implementation.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<String> {
        Some(match name {
            "dispatch_id" => self.dispatch_id.to_string(),
            "execution_id" => self.execution_id.to_string(),
            "result_id" => self.result_id.to_string(),
            "binding_id" => self.binding_id.to_string(),
            "verifier_card_uid" => self.verifier_card_uid.to_string(),
            "verifier_ref" => self.verifier_ref.clone(),
            "subject_uid" => self.subject_uid.to_string(),
            "subject_ref" => self.subject_ref.clone(),
            "verdict" => <&'static str>::from(self.verdict).to_owned(),
            "completed_at" => self.completed_at.to_rfc3339(),
            "summary" => self.summary.clone(),
            _ if name.starts_with("group.") => return self.group.as_ref()?.field(name),
            _ => return self.drift?.field(name).map(|count| count.to_string()),
        })
    }

    /// Render `template` with this context's fields.
    ///
    /// # Errors
    /// Returns the template error for a malformed or unknown placeholder.
    pub fn render(&self, template: &str) -> Result<String, String> {
        render_template(template, |name| self.field(name))
    }
}

/// Render `{{field}}` placeholders in `template` through `lookup`.
///
/// The grammar is closed: `{{`, optional spaces, one known field name,
/// optional spaces, `}}`. Validation and delivery share this one parser;
/// validation passes a lookup that accepts every known field.
///
/// # Errors
/// Returns a reason for an unterminated placeholder or an unknown field.
pub fn render_template(
    template: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find("}}")
            .ok_or_else(|| "unterminated {{ placeholder".to_owned())?;
        let name = after[..end].trim();
        if !OperatorFailureContext::FIELDS.contains(&name) {
            return Err(format!(
                "unknown template field {name:?}; allowed: {}",
                OperatorFailureContext::FIELDS.join(", ")
            ));
        }
        out.push_str(&lookup(name).ok_or_else(|| {
            format!("template field {name:?} does not apply to this Verifier implementation")
        })?);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The literal origin of an HTTP reaction URL template.
///
/// The origin (scheme, host, port) precedes any placeholder, so registration
/// can compare it with a connection's stored authority before any rendering.
///
/// # Errors
/// Returns a reason when a placeholder appears in the origin or the origin is
/// not a valid [`HttpsOrigin`].
pub fn operator_url_origin(url: &str) -> Result<HttpsOrigin, String> {
    let authority_start = url.find("://").map_or(0, |i| i + 3);
    let origin_end = url[authority_start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| authority_start + i);
    let origin = &url[..origin_end];
    if origin.contains("{{") {
        return Err("templates may appear only in the URL path and query".to_owned());
    }
    HttpsOrigin::parse(origin).map_err(|error| error.to_string())
}

/// The refusal of one invalid reaction or destination field.
fn invalid_operator(field: &str, at: &str, reason: String) -> WyrdError {
    WyrdError::SpecInvalidOperator {
        message: format!("{field}{at}: {reason}"),
        details: serde_json::json!({ "field": format!("{field}{at}"), "reason": reason }),
    }
}

/// Check one template's grammar and that every field applies to `verifier`.
///
/// # Errors
/// Returns [`WyrdError::SpecInvalidOperator`] naming `field` and `at`.
fn check_template(
    field: &str,
    at: &str,
    template: &str,
    verifier: Option<&VerifierSpec>,
) -> Result<(), WyrdError> {
    render_template(template, |name| {
        field_applies(name, verifier).then(String::new)
    })
    .map(drop)
    .map_err(|reason| invalid_operator(field, at, reason))
}

/// Refuse an empty, malformed, or server-owned header name.
fn check_header_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    if !valid {
        return Err(format!("{name:?} is not a valid header name"));
    }
    if FORBIDDEN_HTTP_HEADERS
        .iter()
        .any(|forbidden| name.eq_ignore_ascii_case(forbidden))
    {
        return Err(format!("header {name} is owned by the server"));
    }
    Ok(())
}

/// Validate every string template inside a JSON body through `lookup`.
fn check_body_templates(
    value: &Value,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    match value {
        Value::String(text) => render_template(text, lookup).map(drop),
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| check_body_templates(item, lookup)),
        Value::Object(map) => map
            .values()
            .try_for_each(|item| check_body_templates(item, lookup)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    //! Pure validation of Operator templates, origins, and headers.

    use super::*;

    /// Build an HTTP action with `url`, `headers`, and `auth`.
    ///
    /// # Panics
    /// Panics when the fixture is not a valid HTTP reaction.
    fn http(url: &str, headers: Value, auth: Value) -> HttpAction {
        let mut value = serde_json::json!({
            "kind": "http", "method": "post", "url": url, "headers": headers,
            "body": { "text": "{{ summary }}", "ids": ["{{execution_id}}"] }
        });
        if !auth.is_null() {
            value["auth"] = auth;
        }
        match serde_json::from_value(value).expect("test_setup: reaction parses") {
            Reaction::Http(action) => action,
            Reaction::Destination(_) => panic!("test_setup: an http reaction"),
        }
    }

    /// Known fields render; unknown and unterminated placeholders are refused.
    #[test]
    fn templates_accept_only_the_closed_context_fields() {
        let rendered = render_template("run {{execution_id}} / {{ summary }}", |name| {
            Some(name.to_uppercase())
        })
        .expect("known fields render");
        assert_eq!(rendered, "run EXECUTION_ID / SUMMARY");
        assert!(render_template("{{secret}}", |_| Some(String::new())).is_err());
        assert!(render_template("{{execution_id", |_| Some(String::new())).is_err());
    }

    /// Drift fields render from the frozen counts and apply only to a
    /// binding whose Verifier has exactly one drift check; without a
    /// Verifier every known field is accepted, and removed fields are unknown.
    #[test]
    fn drift_fields_need_exactly_one_drift_check() {
        let counts = DriftCounts {
            drifted_features: 3,
            total_features: 20,
        };
        let rendered = render_template(
            "{{drift.drifted_features}}/{{ drift.total_features }}",
            |name| counts.field(name).map(|count| count.to_string()),
        )
        .expect("drift fields render");
        assert_eq!(rendered, "3/20");
        for removed in ["{{run_id}}", "{{eval.total_tasks}}"] {
            let refusal = render_template(removed, |_| Some(String::new()))
                .expect_err("a removed field is unknown");
            assert!(refusal.contains("unknown template field"), "{refusal}");
        }

        let drift = |id: &str| {
            serde_json::json!({
                "id": id, "statement": "stable",
                "check": {"kind": "drift", "on": "inputs.current", "method": "Spc",
                    "signal": {"kind": "Distribution", "baseline_ref": {"kind": "Data", "name": "train", "version": "1.0.0"}, "features": ["latency"]},
                    "condition": {"kind": "Statistical"},
                    "profile": {"kind": "Spc", "sample_size": 5}}
            })
        };
        let verifier = |requirements: Vec<Value>| -> VerifierSpec {
            serde_json::from_value(serde_json::json!({
                "inputs": {"current": {"type": "samples", "features": ["latency"]}},
                "requirements": requirements
            }))
            .expect("test_setup: drift Verifier parses")
        };
        let one = verifier(vec![drift("latency-stable")]);
        let two = verifier(vec![drift("latency-stable"), drift("latency-steady")]);
        let assertion: VerifierSpec = serde_json::from_value(serde_json::json!({
            "inputs": {"answer": {"type": "json"}},
            "requirements": [{"id": "present", "statement": "answer present", "check": {
                "kind": "assert", "path": "inputs.answer", "operator": "is_not_null"
            }}]
        }))
        .expect("test_setup: assertion Verifier parses");
        let drift_hook = http(
            "https://hooks.example.com/{{drift.total_features}}",
            serde_json::json!({}),
            Value::Null,
        );
        assert!(drift_hook.validate("spec", None).is_ok());
        assert!(drift_hook.validate("spec", Some(&one)).is_ok());
        for refused in [&two, &assertion] {
            let error = drift_hook
                .validate("spec", Some(refused))
                .expect_err("drift counts do not apply");
            assert!(error.to_string().contains("does not apply"), "{error}");
        }
    }

    /// Destination targets, message overrides, and HTTP reactions validate; each
    /// violation and the retired inline `notify` form are refused.
    #[test]
    fn validate_refuses_each_shape_violation() {
        let channel = |value: Value| -> NotifyChannel {
            serde_json::from_value(value).expect("test_setup: channel parses")
        };
        let slack = channel(serde_json::json!({
            "kind": "slack", "connection": "ops-slack", "channel_id": "C1", "text": "{{env.TOKEN}}"
        }));
        assert_eq!(
            slack
                .validate("destination", None, None)
                .expect_err("unknown field")
                .code(),
            "WYRD_SPEC_400_INVALID_OPERATOR"
        );
        assert!(
            slack
                .validate("destination", None, Some("{{verifier_ref}} failed"))
                .is_ok(),
            "an override replaces the default message"
        );
        let pager = channel(serde_json::json!({
            "kind": "pager_duty", "connection": "pagerduty", "route": " ", "severity": "error", "summary": "{{summary}}"
        }));
        assert!(pager.validate("destination", None, None).is_err());
        let retired: Result<Reaction, _> = serde_json::from_value(serde_json::json!({
            "kind": "notify",
            "channel": { "kind": "slack", "connection": "ops-slack", "channel_id": "C1", "text": "failed" }
        }));
        assert!(retired.is_err(), "a binding names a destination instead");
        let reaction: Reaction = serde_json::from_value(serde_json::json!({
            "kind": "destination", "destination": "oncall", "message": "{{env.TOKEN}}"
        }))
        .expect("test_setup: reaction parses");
        assert!(reaction.validate("spec", None).is_err());

        let auth =
            serde_json::json!({ "scheme": "header", "name": "X-Api-Key", "connection": "hooks" });
        assert!(
            http(
                "https://hooks.example.com/v1/{{execution_id}}",
                serde_json::json!({}),
                auth.clone()
            )
            .validate("spec", None)
            .is_ok()
        );
        for (url, headers, auth) in [
            (
                "https://{{execution_id}}.example.com/",
                serde_json::json!({}),
                Value::Null,
            ),
            (
                "ftp://hooks.example.com/",
                serde_json::json!({}),
                Value::Null,
            ),
            (
                "http://hooks.example.com/",
                serde_json::json!({}),
                Value::Null,
            ),
            (
                "https://hooks.example.com/",
                serde_json::json!({ "AUTHORIZATION": "x" }),
                Value::Null,
            ),
            (
                "https://hooks.example.com/",
                serde_json::json!({ "Idempotency-Key": "x" }),
                Value::Null,
            ),
            (
                "https://hooks.example.com/",
                serde_json::json!({ "x-api-key": "x" }),
                auth.clone(),
            ),
            (
                "https://hooks.example.com/",
                serde_json::json!({}),
                serde_json::json!({ "scheme": "header", "name": "Host", "connection": "hooks" }),
            ),
        ] {
            assert!(
                http(url, headers, auth).validate("spec", None).is_err(),
                "{url}"
            );
        }
    }

    /// The URL origin is extracted literally before any placeholder.
    #[test]
    fn url_origin_is_literal_and_normalized() {
        let origin =
            operator_url_origin("https://Hooks.Example.com:443/a/{{execution_id}}?q={{summary}}")
                .expect("literal origin");
        assert_eq!(origin.as_str(), "https://hooks.example.com");
        assert!(operator_url_origin("https://user@hooks.example.com/").is_err());
    }

    /// Authority matches only the same provider, and for HTTP only the same
    /// normalized origin and auth scheme, with header names compared
    /// case-insensitively.
    #[test]
    fn authority_matches_provider_origin_and_scheme() {
        let header =
            serde_json::json!({ "scheme": "header", "name": "x-api-key", "connection": "hooks" });
        let op = http(
            "https://Hooks.Example.com:443/v1/{{execution_id}}",
            serde_json::json!({}),
            header,
        );
        assert_eq!(
            op.connection().map(|(p, n)| (p, n.as_str())),
            Some((OperatorProvider::Http, "hooks"))
        );
        let stored = |origin: &str, auth: HttpAuthScheme| OperatorConnectionConfig::Http {
            origin: HttpsOrigin::parse(origin).expect("origin"),
            auth,
        };
        let header_scheme = || HttpAuthScheme::Header {
            name: "X-Api-Key".to_owned(),
        };
        assert!(op.matches_authority(&stored("https://hooks.example.com", header_scheme())));
        assert!(!op.matches_authority(&stored("https://hooks.example.com:8443", header_scheme())));
        assert!(!op.matches_authority(&stored("https://other.example.com", header_scheme())));
        assert!(
            !op.matches_authority(&stored("https://hooks.example.com", HttpAuthScheme::Bearer))
        );
        assert!(!op.matches_authority(&OperatorConnectionConfig::PagerDuty {}));
        let open = http(
            "https://hooks.example.com/x",
            serde_json::json!({}),
            Value::Null,
        );
        assert!(open.connection().is_none());
    }

    /// A `/`-prefixed URL validates only with `auth` naming an http
    /// connection, and then agrees with any stored origin of the same scheme.
    #[test]
    fn path_only_url_requires_a_named_http_connection() {
        let auth = serde_json::json!({ "scheme": "bearer", "connection": "hooks" });
        let named = http("/v1/{{execution_id}}", serde_json::json!({}), auth);
        assert!(named.validate("spec", None).is_ok());
        assert!(named.matches_authority(&OperatorConnectionConfig::Http {
            origin: HttpsOrigin::parse("https://staging.example.com").expect("origin"),
            auth: HttpAuthScheme::Bearer,
        }));
        let anonymous = http("/v1/{{execution_id}}", serde_json::json!({}), Value::Null);
        assert_eq!(
            anonymous
                .validate("spec", None)
                .expect_err("path-only URL without a connection")
                .code(),
            "WYRD_SPEC_400_INVALID_OPERATOR"
        );
    }
}
