//! Workspace notification destination contracts.
//!
//! A destination is a named [`NotifyChannel`]: a connection, its non-secret
//! routing, and a default message. Bindings name it, and delivery sends
//! through it. No contract here carries a credential. A test send names an
//! unchanged saved destination or carries a draft target, sends one fixed
//! synthetic message, and reports only what the provider answered.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::card::operator::NotifyChannel;
use crate::ids::{DestinationId, DestinationName, DestinationTestId};
use crate::operator_connection::{OperatorConnectionStatus, OperatorProvider};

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
    pub reason: Option<String>,
    /// When the outcome was known.
    pub tested_at: DateTime<Utc>,
}
