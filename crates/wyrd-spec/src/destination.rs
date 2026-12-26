//! Workspace notification destination contracts.
//!
//! A destination is a named [`NotifyChannel`]: a connection, its non-secret
//! routing, and a default message. Bindings name it, and delivery sends
//! through it. No contract here carries a credential. A test send names an
//! unchanged saved destination or carries a draft target, sends one fixed
//! synthetic message, and reports only what the provider answered.
//! Delivery and test history carry identities, frozen non-secret targets, and
//! stable reasons, never a rendered message or provider response.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::card::operator::NotifyChannel;
use crate::ids::{
    BindingId, CardUid, DestinationId, DestinationName, DestinationTestId, ExecutionId,
    OperatorDispatchId,
};
use crate::operator_connection::{OperatorConnectionStatus, OperatorProvider};
use crate::reference::CardRef;

/// `POST /v1/tenants/{tenantKey}/destinations` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateDestinationRequest {
    /// Immutable name bindings declare, unique in the workspace.
    pub name: DestinationName,
    /// Connection, routing, and default message.
    pub channel: NotifyChannel,
}

/// `PATCH /v1/tenants/{tenantKey}/destinations/{destination_id}` body.
///
/// Omitted fields are kept. The name is not patchable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct UpdateDestinationRequest {
    /// The revision this edit was prepared from; a destination changed since
    /// then refuses it.
    pub revision: i64,
    /// Replacement connection, routing, and default message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<NotifyChannel>,
    /// New status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<OperatorConnectionStatus>,
}

/// One workspace destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DestinationView {
    /// Destination identity, kept across every edit.
    pub destination_id: DestinationId,
    /// Immutable name.
    pub name: DestinationName,
    /// Connection, routing, and default message.
    pub channel: NotifyChannel,
    /// Whether bindings, delivery, and tests may use it.
    pub status: OperatorConnectionStatus,
    /// Advances by one on every change.
    pub revision: i64,
}

/// Query of `GET /v1/tenants/{tenantKey}/destinations`: keyset paging in name
/// order. Every reply is one bounded page; follow `next` for the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct DestinationQuery {
    /// Page size between 1 and 200; 100 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200))]
    #[cfg_attr(feature = "server", param(minimum = 1, maximum = 200))]
    pub limit: Option<u32>,
    /// Last `name` of the previous page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", param(value_type = Option<String>))]
    pub after: Option<DestinationName>,
}

/// One page of the workspace's destinations, ordered by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DestinationPage {
    /// Destinations.
    pub destinations: Vec<DestinationView>,
    /// `after` for the next page; `null` when no further destination exists.
    #[serde(default)]
    pub next: Option<DestinationName>,
}

/// `POST /v1/tenants/{tenantKey}/destination-tests` body: the target one
/// synthetic message is sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "target", rename_all = "snake_case", deny_unknown_fields)]
pub enum DestinationTestRequest {
    /// The saved target, unchanged. Needs only `destinations:invoke` on it.
    Saved {
        /// The destination to test.
        destination_id: DestinationId,
        /// The revision whose target was confirmed; when given, a destination
        /// changed since then is refused instead of sent to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
    },
    /// An unsaved target. Needs workspace `destinations:write` and
    /// `destinations:invoke` plus `connections:use` on its connection, even
    /// when it edits a saved destination. Nothing is saved.
    Draft {
        /// The saved destination this draft edits, when there is one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destination_id: Option<DestinationId>,
        /// The unsaved connection, routing, and default message.
        channel: NotifyChannel,
    },
}

/// What is known about one test send.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum DestinationTestOutcome {
    /// Slack confirmed the message was posted, or PagerDuty accepted the
    /// event. Acceptance does not prove an incident or page was created.
    Accepted,
    /// The provider refused the message, or it could not be sent.
    Failed,
    /// No answer arrived, so the message may or may not have been delivered.
    /// It is never sent again automatically.
    Unknown,
}

/// Why a delivery attempt, a dispatch, or a test send did not succeed.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum DeliveryFailureReason {
    /// The execution's subject may no longer use the destination, or may no
    /// longer send HTTP reactions.
    AuthorityRefused,
    /// The subject's current authority could not be read this attempt.
    AuthorityUnavailable,
    /// The destination the dispatch froze is missing or disabled.
    DestinationUnavailable,
    /// The frozen HTTP reaction no longer resolves on its owner Card.
    OperatorUnavailable,
    /// The named connection is missing, disabled, of another provider, or of
    /// another authority; deliberately one reason for all four.
    ConnectionUnavailable,
    /// The key provider or the credential store could not supply the
    /// credential this attempt.
    CredentialStoreUnavailable,
    /// The stored credential failed authentication or does not fit its
    /// provider.
    CredentialInvalid,
    /// A template, URL, or header could not be rendered into a valid request.
    InvalidRequest,
    /// The destination resolves to an address this deployment must not reach,
    /// or redirected to another origin.
    DestinationRejected,
    /// The destination could not be reached or its answer was cut short.
    DestinationUnreachable,
    /// The attempt exceeded its timeout, so it may have been delivered.
    AttemptTimedOut,
    /// The provider answered with a transient failure (408, 429, 5xx, or a
    /// provider-declared transient error).
    ProviderTransient,
    /// The provider refused the request as a permission, configuration, or
    /// payload error.
    ProviderRejected,
    /// The dispatch's delivery deadline passed.
    DeadlineExceeded,
    /// The dispatch's attempt budget was spent.
    AttemptsExhausted,
}

/// A recorded failure reason as it is read back: one this contract defines, or
/// the text of one it does not, such as a reason since retired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum DeliveryReason {
    /// A defined reason.
    Known(DeliveryFailureReason),
    /// Any other recorded text, kept as it was stored.
    Unknown(String),
}

impl DeliveryReason {
    /// The stored spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(reason) => (*reason).into(),
            Self::Unknown(text) => text,
        }
    }
}

impl From<String> for DeliveryReason {
    /// Reads stored text, keeping what this contract does not define.
    fn from(text: String) -> Self {
        text.parse().map_or(Self::Unknown(text), Self::Known)
    }
}

/// The result of one test send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DestinationTestResult {
    /// Identity of this test and its retained record.
    pub test_id: DestinationTestId,
    /// The provider the message was sent through.
    pub provider: OperatorProvider,
    /// What is known about the send.
    pub outcome: DestinationTestOutcome,
    /// Stable reason of a `failed` or `unknown` outcome, such as
    /// `provider_rejected`; never provider response content.
    #[serde(default)]
    pub reason: Option<DeliveryReason>,
    /// When the outcome was known.
    pub tested_at: DateTime<Utc>,
}

/// Most destinations one latest-outcome read may name, a full destination page.
pub const LATEST_DELIVERIES_MAX: usize = 200;

/// Most rows one page of delivery or test history holds.
pub const DELIVERY_PAGE_MAX: u32 = 50;

/// How one settled delivery attempt left its dispatch.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum DeliveryOutcome {
    /// The provider accepted the message; for PagerDuty that does not prove an
    /// incident or page was created.
    Delivered,
    /// The attempt failed and another is scheduled automatically.
    Retrying,
    /// The dispatch failed and is never attempted again.
    Failed,
}

/// Whose message a dispatch froze.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum MessageSource {
    /// The destination's default message.
    Destination,
    /// The binding's own message.
    Binding,
}

/// The destination target a dispatch froze when its execution settled. Every
/// attempt sends to it, whatever the destination says now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DeliveryTarget {
    /// The destination it came from, which may since have changed.
    pub destination_id: DestinationId,
    /// Its name.
    pub name: DestinationName,
    /// Its revision at dispatch.
    pub revision: i64,
    /// Connection, routing, and message template at dispatch.
    pub channel: NotifyChannel,
    /// Whether the template is the destination's or the binding's.
    pub message_source: MessageSource,
}

/// One recorded outcome of a dispatch: one reaction of one execution, to its
/// failure or to a changed group verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DestinationDelivery {
    /// The dispatch, shared by all its attempts.
    pub dispatch_id: OperatorDispatchId,
    /// The execution reacted to.
    pub execution_id: ExecutionId,
    /// The binding that declared the reaction.
    pub binding_id: BindingId,
    /// Exact Verifier Card UID.
    pub verifier_card_uid: CardUid,
    /// Exact Verifier as `Kind/name@version`.
    pub verifier_ref: String,
    /// Exact verified Card as `Kind/name@version`.
    pub subject_ref: String,
    /// The frozen target; `null` for an HTTP reaction.
    #[serde(default)]
    pub target: Option<DeliveryTarget>,
    /// Attempts charged when the outcome was recorded; `0` when the deadline
    /// passed before the first.
    pub attempt: u32,
    /// How the attempt left the dispatch.
    pub outcome: DeliveryOutcome,
    /// Stable reason of a `retrying` or `failed` outcome, such as
    /// `provider_transient`; never provider response content.
    #[serde(default)]
    pub reason: Option<DeliveryReason>,
    /// When a `retrying` dispatch becomes eligible again.
    #[serde(default)]
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// When the outcome was recorded.
    pub occurred_at: DateTime<Utc>,
}

/// `POST /v1/tenants/{tenantKey}/destination-deliveries/latest` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct LatestDeliveriesRequest {
    /// The destinations to read, 1 to 200.
    #[schemars(length(min = 1, max = 200))]
    pub destination_ids: Vec<DestinationId>,
    /// Oldest outcome considered, inclusive.
    pub from: DateTime<Utc>,
    /// Newest outcome considered, exclusive.
    pub to: DateTime<Utc>,
}

/// The newest readable outcome of each requested destination. A destination
/// with none in the range, or none the caller may read, is absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct LatestDeliveriesResponse {
    /// At most one outcome per destination.
    pub deliveries: Vec<DestinationDelivery>,
}

/// `POST /v1/tenants/{tenantKey}/destination-deliveries/search` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SearchDeliveriesRequest {
    /// Only this destination's dispatches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_id: Option<DestinationId>,
    /// Only dispatches whose latest outcome is this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<DeliveryOutcome>,
    /// Oldest outcome considered, inclusive.
    pub from: DateTime<Utc>,
    /// Newest outcome considered, exclusive.
    pub to: DateTime<Utc>,
    /// Page size between 1 and 50; 50 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One page of dispatches, each at its latest outcome, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SearchDeliveriesResponse {
    /// Dispatches the caller may read.
    pub items: Vec<DestinationDelivery>,
    /// `cursor` of the next page; `null` on the last.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// One dispatch: its recorded attempts and the other reactions of its
/// execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DestinationDeliveryDetail {
    /// Every recorded outcome of the dispatch, newest first; never empty.
    pub attempts: Vec<DestinationDelivery>,
    /// The latest outcome of each other dispatch of the same execution. One
    /// the caller may not read is absent, and nothing says so.
    pub siblings: Vec<DestinationDelivery>,
}

/// `POST /v1/tenants/{tenantKey}/destination-references/search` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SearchDestinationReferencesRequest {
    /// The destination whose references are read.
    pub destination_id: DestinationId,
    /// `next_cursor` of the previous page for the same destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One authored reaction of a Card version's bindings that sends to the
/// destination. Each one keeps the destination from being removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DestinationReference {
    /// The exact Card version whose bindings declare it, with its UID.
    pub card_ref: CardRef,
    /// Whether it sends the destination's message or the binding's own.
    pub message_source: MessageSource,
}

/// One page of at most 50 references, the newest Card version first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SearchDestinationReferencesResponse {
    /// References of Cards the caller may read. Others are absent, and
    /// nothing says so.
    pub items: Vec<DestinationReference>,
    /// `cursor` of the next page; `null` on the last.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// `POST /v1/tenants/{tenantKey}/destination-tests/search` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SearchDestinationTestsRequest {
    /// Only tests naming this destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_id: Option<DestinationId>,
    /// Oldest test considered, inclusive.
    pub from: DateTime<Utc>,
    /// Newest test considered, exclusive.
    pub to: DateTime<Utc>,
    /// Page size between 1 and 50; 50 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u32>,
    /// `next_cursor` of the previous page of the same selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One recorded test send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DestinationTestRecord {
    /// The saved destination it named; `null` for a draft that edits none.
    #[serde(default)]
    pub destination_id: Option<DestinationId>,
    /// Whether the target sent to was unsaved.
    pub draft: bool,
    /// The connection it was sent through.
    pub connection: String,
    /// The Slack channel ID or PagerDuty route it was sent to.
    pub routing: String,
    /// What the provider answered.
    pub result: DestinationTestResult,
}

/// One page of test sends, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SearchDestinationTestsResponse {
    /// Tests the caller may read.
    pub items: Vec<DestinationTestRecord>,
    /// `cursor` of the next page; `null` on the last.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    //! Reading recorded failure reasons.

    use super::{DeliveryFailureReason, DeliveryReason};

    /// Stored and wire text reads as the defined reason, and text this
    /// contract does not define survives unchanged.
    #[test]
    fn a_recorded_reason_is_known_or_kept() {
        for (text, expected) in [
            (
                "connection_unavailable",
                DeliveryReason::Known(DeliveryFailureReason::ConnectionUnavailable),
            ),
            (
                "retired_reason",
                DeliveryReason::Unknown("retired_reason".to_owned()),
            ),
        ] {
            assert_eq!(DeliveryReason::from(text.to_owned()), expected);
            let wire = serde_json::json!(text);
            assert_eq!(
                serde_json::from_value::<DeliveryReason>(wire.clone()).expect("reason reads"),
                expected
            );
            assert_eq!(serde_json::to_value(&expected).expect("writes"), wire);
            assert_eq!(expected.as_str(), text);
        }
    }
}
