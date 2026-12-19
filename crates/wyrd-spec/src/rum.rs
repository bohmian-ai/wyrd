//! Browser real-user monitoring (RUM) contracts.
//!
//! A tenant [`RumApplication`] names one browser application, the Service
//! family whose exact versions are its releases, and the deployment
//! environments it may report. The browser SDK posts a [`RumBatch`] to the
//! application's own same-origin relay, which holds a scoped Wyrd service
//! credential and forwards the batch to
//! `POST /v1/tenants/{tenantKey}/rum/applications/{name}/batches`. Nothing in a batch chooses the
//! tenant, application, Service, or authority: the server takes those from
//! the authenticated caller and the stored application, validates the
//! declared release and environment against them, and stamps attribution and
//! ingestion time on every stored row of `bifrost.rum.events`.
//!
//! Every event and batch carries a stable client identity. A retried batch
//! keeps its `batch_id` and its events keep their `event_id`s, and the server
//! stores each event of an application once, across batches.
//!
//! Source maps are private tenant artifacts identified by application,
//! release, and minified path, or by a build debug id; see
//! [`RumSourceArtifact`]. Reading a resolved stack requires the separate
//! `rum_source:read` permission, so event read alone never exposes source.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ids::{CardName, RumApplicationName, RumSourceArtifactId};

/// Most events one batch may hold.
pub const MAX_BATCH_EVENTS: usize = 1_000;
/// Most bytes one batch body may hold.
pub const MAX_BATCH_BYTES: usize = 1024 * 1024;
/// Most bytes one uploaded source map may hold.
pub const MAX_SOURCE_MAP_BYTES: usize = 32 * 1024 * 1024;
/// Most environments one application may list.
pub const MAX_ENVIRONMENTS: usize = 32;
/// Longest release, environment, or SDK token.
pub const MAX_TOKEN: usize = 128;
/// Longest view, resource, action, or user name.
pub const MAX_NAME: usize = 512;
/// Longest error message.
pub const MAX_MESSAGE: usize = 2048;
/// Longest raw error stack.
pub const MAX_STACK: usize = 16 * 1024;

/// Most stack files one error may name a build debug id for.
pub const MAX_DEBUG_IDS: usize = 64;
/// Longest minified asset path of a source artifact.
pub const MAX_PATH: usize = 1024;

/// Why a RUM document is not valid, naming the offending field.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {reason}")]
pub struct RumContractError {
    /// JSON path of the offending field, such as `events[3].vital.unit`.
    pub field: String,
    /// What the field must satisfy.
    pub reason: String,
}

impl RumContractError {
    /// A refusal of `field` because it must satisfy `reason`.
    pub fn new(field: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            reason: reason.into(),
        }
    }
}

/// Refuses `value` unless it is 1..=`limit` characters without control characters.
///
/// # Errors
/// Returns [`RumContractError`] naming `field` when `value` is empty,
/// too long, or holds a control character.
fn text(field: &str, value: &str, limit: usize) -> Result<(), RumContractError> {
    if value.is_empty() || value.chars().count() > limit {
        return Err(RumContractError::new(
            field,
            format!("must be 1 to {limit} characters"),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(RumContractError::new(
            field,
            "must not contain control characters",
        ));
    }
    Ok(())
}

/// Refuses `value` unless it is 0..=`limit` characters.
///
/// # Errors
/// Returns [`RumContractError`] naming `field` when `value` is too long.
fn bounded(field: &str, value: &str, limit: usize) -> Result<(), RumContractError> {
    if value.chars().count() > limit {
        return Err(RumContractError::new(
            field,
            format!("must be at most {limit} characters"),
        ));
    }
    Ok(())
}

/// Refuses `value` unless it is a finite, non-negative number.
///
/// # Errors
/// Returns [`RumContractError`] naming `field` for a NaN, infinite or
/// negative value.
fn measure(field: &str, value: f64) -> Result<(), RumContractError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(RumContractError::new(
            field,
            "must be a finite, non-negative number",
        ))
    }
}

/// Refuses `value` unless it is `len` lowercase hex digits, not all zero.
///
/// # Errors
/// Returns [`RumContractError`] naming `field` when `value` is not `len`
/// lowercase hex digits or is all zero.
fn trace_hex(field: &str, value: &str, len: usize) -> Result<(), RumContractError> {
    let hex = value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if hex && value.bytes().any(|byte| byte != b'0') {
        Ok(())
    } else {
        Err(RumContractError::new(
            field,
            format!("must be {len} lowercase hex digits, not all zero"),
        ))
    }
}

/// Create or replace one RUM application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumApplicationWrite {
    /// Service family whose exact versions are this application's releases.
    pub service: CardName,
    /// Deployment environments the application may report; non-empty.
    pub environments: BTreeSet<String>,
}

impl RumApplicationWrite {
    /// Refuses an empty or oversized environment list and an invalid
    /// environment name.
    ///
    /// # Errors
    /// Returns [`RumContractError`] naming the first invalid field.
    pub fn validate(&self) -> Result<(), RumContractError> {
        if self.environments.is_empty() || self.environments.len() > MAX_ENVIRONMENTS {
            return Err(RumContractError::new(
                "environments",
                format!("must list 1 to {MAX_ENVIRONMENTS} environments"),
            ));
        }
        for environment in &self.environments {
            text("environments", environment, MAX_TOKEN)?;
        }
        Ok(())
    }
}

/// One stored RUM application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumApplication {
    /// Tenant-unique application name.
    pub name: RumApplicationName,
    /// Server-minted identity stamped on every event row.
    pub application_id: Uuid,
    /// Service family whose exact versions are this application's releases.
    pub service: CardName,
    /// Deployment environments the application may report.
    pub environments: BTreeSet<String>,
    /// When the application was created.
    pub created_at: DateTime<Utc>,
    /// When the application was last replaced.
    pub updated_at: DateTime<Utc>,
}

/// The tenant's RUM applications the caller may read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumApplicationList {
    /// Applications ordered by name, at most the page's limit.
    pub applications: Vec<RumApplication>,
    /// When more readable applications follow, the name to pass as `after`
    /// for the next page; `None` on the last page.
    #[serde(default)]
    pub next_after: Option<RumApplicationName>,
}

/// One keyset page of the application listing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct RumApplicationPage {
    /// Return applications named after this one; absent for the first page.
    #[serde(default)]
    pub after: Option<RumApplicationName>,
    /// Most applications returned, 1 to 500; default 100.
    #[serde(default)]
    pub limit: Option<u32>,
}

impl RumApplicationPage {
    /// The validated page size.
    ///
    /// # Errors
    /// Returns [`RumContractError`] for a limit outside 1..=500.
    pub fn limit(&self) -> Result<u32, RumContractError> {
        match self.limit {
            None => Ok(100),
            Some(limit @ 1..=500) => Ok(limit),
            Some(_) => Err(RumContractError::new("limit", "must be from 1 to 500")),
        }
    }
}

/// The SDK that collected a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumSdk {
    /// SDK name, such as `wyrd-ai/browser`.
    pub name: String,
    /// SDK version.
    pub version: String,
}

/// One view: an initial page load or an SPA route change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumView {
    /// Normalized route name.
    pub name: String,
    /// How the view began.
    pub loading_type: RumLoadingType,
    /// Which Web Vitals the browser can measure; `false` means unknown.
    pub vital_support: RumVitalSupport,
}

/// How a view began.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumLoadingType {
    /// The document's own load.
    Initial,
    /// A client-side route change.
    RouteChange,
}

/// Web Vitals the browser of a view can measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumVitalSupport {
    /// Largest Contentful Paint.
    pub lcp: bool,
    /// Interaction to Next Paint.
    pub inp: bool,
    /// Cumulative Layout Shift.
    pub cls: bool,
}

/// How a browser request was issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumInitiator {
    /// `fetch`.
    Fetch,
    /// `XMLHttpRequest`.
    Xhr,
}

/// How a browser request settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumResourceOutcome {
    /// A response arrived, whatever its status.
    Ok,
    /// The request failed without a response.
    Error,
    /// The request was aborted.
    Aborted,
}

/// One `fetch` or XHR request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumResource {
    /// How the request was issued.
    pub initiator: RumInitiator,
    /// Upper-case HTTP method.
    pub method: String,
    /// Normalized resource name.
    pub url: String,
    /// Response status, when a response arrived.
    #[serde(default)]
    pub status_code: Option<u16>,
    /// Elapsed milliseconds from the call to its settlement.
    pub duration_ms: f64,
    /// How the request settled.
    pub outcome: RumResourceOutcome,
    /// W3C trace id sent with the request, for an allowed trace origin.
    #[serde(default)]
    pub trace_id: Option<String>,
    /// W3C parent span id sent with the request; present with `trace_id`.
    #[serde(default)]
    pub span_id: Option<String>,
}

/// Where a browser error came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumErrorSource {
    /// An uncaught error.
    Error,
    /// An unhandled promise rejection.
    UnhandledRejection,
    /// An error the application recorded.
    Manual,
}

/// One JavaScript error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumError {
    /// Where the error came from.
    pub source: RumErrorSource,
    /// Error constructor name.
    #[serde(rename = "type")]
    pub error_type: String,
    /// Error message.
    pub message: String,
    /// Raw minified stack, preserved as received.
    #[serde(default)]
    pub stack: Option<String>,
    /// Build debug id of each stack file URL that registered one, at most
    /// [`MAX_DEBUG_IDS`]; resolution prefers a debug-id artifact over the
    /// release and path.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub debug_ids: BTreeMap<String, Uuid>,
}

/// One explicit named action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumAction {
    /// Application-chosen action name.
    pub name: String,
    /// Duration the application measured, in milliseconds.
    #[serde(default)]
    pub duration_ms: Option<f64>,
}

/// One long task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumLongTask {
    /// Task duration in milliseconds.
    pub duration_ms: f64,
}

/// A Core Web Vital.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub enum RumVitalName {
    /// Largest Contentful Paint, in milliseconds.
    #[serde(rename = "LCP")]
    Lcp,
    /// Interaction to Next Paint, in milliseconds.
    #[serde(rename = "INP")]
    Inp,
    /// Cumulative Layout Shift, unitless.
    #[serde(rename = "CLS")]
    Cls,
}

impl RumVitalName {
    /// Every vital.
    pub const ALL: [Self; 3] = [Self::Lcp, Self::Inp, Self::Cls];

    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lcp => "LCP",
            Self::Inp => "INP",
            Self::Cls => "CLS",
        }
    }

    /// The vital's only unit.
    #[must_use]
    pub const fn unit(self) -> RumVitalUnit {
        match self {
            Self::Lcp | Self::Inp => RumVitalUnit::Ms,
            Self::Cls => RumVitalUnit::Unitless,
        }
    }
}

/// The unit of a vital value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumVitalUnit {
    /// Milliseconds.
    Ms,
    /// A unitless score.
    Unitless,
}

/// One Web Vitals sample; a view's latest sample of a vital is its value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumVital {
    /// The vital.
    pub name: RumVitalName,
    /// Current value in `unit`.
    pub value: f64,
    /// The vital's unit.
    pub unit: RumVitalUnit,
    /// The measurement's identity; its updates share it.
    pub metric_id: String,
}

/// The kind-specific body of one event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RumEventBody {
    /// A view began.
    View {
        /// The view.
        view: RumView,
    },
    /// A request settled.
    Resource {
        /// The request.
        resource: RumResource,
    },
    /// An error occurred.
    Error {
        /// The error.
        error: RumError,
    },
    /// The application recorded an action.
    Action {
        /// The action.
        action: RumAction,
    },
    /// A long task ran.
    LongTask {
        /// The task.
        long_task: RumLongTask,
    },
    /// A vital was sampled.
    Vital {
        /// The sample.
        vital: RumVital,
    },
}

impl RumEventBody {
    /// The `kind` wire spelling.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::View { .. } => "view",
            Self::Resource { .. } => "resource",
            Self::Error { .. } => "error",
            Self::Action { .. } => "action",
            Self::LongTask { .. } => "long_task",
            Self::Vital { .. } => "vital",
        }
    }
}

/// One collected browser event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RumEvent {
    /// Stable event identity, kept across retries and batches.
    pub event_id: Uuid,
    /// Ephemeral anonymous session.
    pub session_id: Uuid,
    /// The view the event happened in, when one had begun.
    #[serde(default)]
    pub view_id: Option<Uuid>,
    /// Position of the event in its session.
    pub sequence: u64,
    /// Browser clock time.
    pub client_time: DateTime<Utc>,
    /// Application-supplied user identity, when deliberately configured.
    #[serde(default)]
    pub user_id: Option<String>,
    /// Kind-specific fields.
    #[serde(flatten)]
    pub body: RumEventBody,
}

impl RumEvent {
    /// Refuses out-of-range fields of this event at `index`.
    ///
    /// # Errors
    /// Returns [`RumContractError`] naming the first invalid field.
    pub fn validate(&self, index: usize) -> Result<(), RumContractError> {
        let at = |field: &str| format!("events[{index}].{field}");
        if let Some(user) = &self.user_id {
            text(&at("user_id"), user, MAX_NAME)?;
        }
        match &self.body {
            RumEventBody::View { view } => text(&at("view.name"), &view.name, MAX_NAME),
            RumEventBody::Resource { resource } => {
                text(&at("resource.method"), &resource.method, 16)?;
                if !resource
                    .method
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase())
                {
                    return Err(RumContractError::new(
                        at("resource.method"),
                        "must be an upper-case HTTP method",
                    ));
                }
                text(&at("resource.url"), &resource.url, MAX_NAME)?;
                measure(&at("resource.duration_ms"), resource.duration_ms)?;
                if let Some(status) = resource.status_code
                    && !(100..=599).contains(&status)
                {
                    return Err(RumContractError::new(
                        at("resource.status_code"),
                        "must be an HTTP status from 100 to 599",
                    ));
                }
                match (&resource.trace_id, &resource.span_id) {
                    (None, None) => Ok(()),
                    (Some(trace), Some(span)) => {
                        trace_hex(&at("resource.trace_id"), trace, 32)?;
                        trace_hex(&at("resource.span_id"), span, 16)
                    }
                    _ => Err(RumContractError::new(
                        at("resource.span_id"),
                        "trace_id and span_id must be present together",
                    )),
                }
            }
            RumEventBody::Error { error } => {
                text(&at("error.type"), &error.error_type, MAX_NAME)?;
                bounded(&at("error.message"), &error.message, MAX_MESSAGE)?;
                if error.debug_ids.len() > MAX_DEBUG_IDS
                    || error.debug_ids.keys().any(|file| file.len() > MAX_NAME)
                {
                    return Err(RumContractError::new(
                        at("error.debug_ids"),
                        format!(
                            "must name at most {MAX_DEBUG_IDS} files of at most {MAX_NAME} bytes"
                        ),
                    ));
                }
                error.stack.as_deref().map_or(Ok(()), |stack| {
                    bounded(&at("error.stack"), stack, MAX_STACK)
                })
            }
            RumEventBody::Action { action } => {
                text(&at("action.name"), &action.name, MAX_NAME)?;
                action.duration_ms.map_or(Ok(()), |duration| {
                    measure(&at("action.duration_ms"), duration)
                })
            }
            RumEventBody::LongTask { long_task } => {
                measure(&at("long_task.duration_ms"), long_task.duration_ms)
            }
            RumEventBody::Vital { vital } => {
                measure(&at("vital.value"), vital.value)?;
                if vital.unit != vital.name.unit() {
                    return Err(RumContractError::new(
                        at("vital.unit"),
                        format!(
                            "{} is measured in {:?}",
                            vital.name.as_str(),
                            vital.name.unit()
                        ),
                    ));
                }
                if self.view_id.is_none() {
                    return Err(RumContractError::new(
                        at("view_id"),
                        "a vital sample belongs to a view",
                    ));
                }
                text(&at("vital.metric_id"), &vital.metric_id, MAX_TOKEN)
            }
        }
    }
}

/// One batch as the browser SDK posts it and the relay forwards it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumBatch {
    /// Stable `UUIDv7` batch identity, kept across retries.
    pub batch_id: Uuid,
    /// Deployed release: an exact version of the application's Service.
    pub release: String,
    /// Deployment environment, one of the application's environments.
    pub environment: String,
    /// Session sampling rate the events were collected under, 0 < rate ≤ 1.
    pub sample_rate: f64,
    /// The collecting SDK.
    pub sdk: RumSdk,
    /// Events in collection order; 1 to [`MAX_BATCH_EVENTS`].
    pub events: Vec<RumEvent>,
}

impl RumBatch {
    /// Refuses a non-v7 batch id, an out-of-range rate or event count,
    /// duplicate event ids, and any invalid event.
    ///
    /// # Errors
    /// Returns [`RumContractError`] naming the first invalid field.
    pub fn validate(&self) -> Result<(), RumContractError> {
        if self.batch_id.get_version_num() != 7 {
            return Err(RumContractError::new("batch_id", "must be a UUIDv7"));
        }
        text("release", &self.release, MAX_TOKEN)?;
        text("environment", &self.environment, MAX_TOKEN)?;
        text("sdk.name", &self.sdk.name, MAX_TOKEN)?;
        text("sdk.version", &self.sdk.version, MAX_TOKEN)?;
        if !(self.sample_rate > 0.0 && self.sample_rate <= 1.0) {
            return Err(RumContractError::new(
                "sample_rate",
                "must be greater than 0 and at most 1",
            ));
        }
        if self.events.is_empty() || self.events.len() > MAX_BATCH_EVENTS {
            return Err(RumContractError::new(
                "events",
                format!("must hold 1 to {MAX_BATCH_EVENTS} events"),
            ));
        }
        let mut seen = HashSet::with_capacity(self.events.len());
        for (index, event) in self.events.iter().enumerate() {
            if !seen.insert(event.event_id) {
                return Err(RumContractError::new(
                    format!("events[{index}].event_id"),
                    "must be unique within the batch",
                ));
            }
            event.validate(index)?;
        }
        Ok(())
    }
}

/// The server's answer to one accepted batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumBatchReceipt {
    /// The batch identity.
    pub batch_id: Uuid,
    /// Events this batch stored, including a retry of this batch's own events.
    pub accepted: u32,
    /// Events an earlier, different batch already stored, which this one skipped.
    pub duplicates: u32,
}

/// The identity one source artifact is uploaded under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct RumSourceArtifactIdentity {
    /// Exact release the map was built for.
    pub release: String,
    /// Path of the minified asset the map describes, such as
    /// `/assets/app.3f2a.js`; required without `debug_id`.
    #[serde(default)]
    pub minified_path: Option<String>,
    /// Build debug id injected into the minified asset and its map.
    #[serde(default)]
    pub debug_id: Option<Uuid>,
}

impl RumSourceArtifactIdentity {
    /// Refuses an identity with neither path nor debug id, or an invalid path.
    ///
    /// # Errors
    /// Returns [`RumContractError`] naming the first invalid field.
    pub fn validate(&self) -> Result<(), RumContractError> {
        text("release", &self.release, MAX_TOKEN)?;
        match &self.minified_path {
            None if self.debug_id.is_none() => Err(RumContractError::new(
                "minified_path",
                "minified_path or debug_id is required",
            )),
            None => Ok(()),
            Some(path) => {
                text("minified_path", path, MAX_PATH)?;
                if path.starts_with('/') && !path.contains("://") {
                    Ok(())
                } else {
                    Err(RumContractError::new(
                        "minified_path",
                        "must be an absolute URL path such as /assets/app.js",
                    ))
                }
            }
        }
    }
}

/// One stored source artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumSourceArtifact {
    /// Server-minted artifact identity.
    pub artifact_id: RumSourceArtifactId,
    /// Exact release.
    pub release: String,
    /// Minified asset path, when uploaded by path.
    pub minified_path: Option<String>,
    /// Build debug id, when uploaded by debug id.
    pub debug_id: Option<Uuid>,
    /// Stored bytes.
    pub size_bytes: u64,
    /// Lowercase hex SHA-256 of the stored bytes.
    pub sha256: String,
    /// When the artifact was uploaded.
    pub uploaded_at: DateTime<Utc>,
}

/// An application's source artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumSourceArtifactList {
    /// Artifacts newest first.
    pub artifacts: Vec<RumSourceArtifact>,
}

/// Whether an error's stack is resolved against an uploaded source map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumMappingStatus {
    /// Resolution has not run yet.
    Pending,
    /// At least one frame resolved through a matching artifact.
    Resolved,
    /// No uploaded artifact matches the stack's release, paths, or debug ids.
    Unmatched,
    /// The matching artifact was deleted.
    Unavailable,
    /// The error carries no parseable stack.
    NotApplicable,
}

/// One frame of a minified or resolved stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumStackFrame {
    /// Function name, when known.
    pub function: Option<String>,
    /// Script URL or original source file.
    pub file: String,
    /// One-based line.
    pub line: u32,
    /// One-based column.
    pub column: u32,
}

/// One resolved frame beside the minified frame it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumResolvedFrame {
    /// The frame as the browser reported it.
    pub minified: RumStackFrame,
    /// The original location, when the frame mapped.
    pub original: Option<RumStackFrame>,
}

/// The mapping of one error's stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumStackMapping {
    /// Mapping status.
    pub status: RumMappingStatus,
    /// Whether the caller holds `rum_source:read`.
    pub source_access: bool,
    /// Resolved frames; present only with source access and a resolved status.
    pub frames: Option<Vec<RumResolvedFrame>>,
}

/// One stored event with its server-stamped context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumStoredEvent {
    /// The event as collected.
    pub event: RumEvent,
    /// The release it was collected under.
    pub release: String,
    /// The environment it was collected under.
    pub environment: String,
    /// Session sampling rate it was collected under.
    pub sample_rate: f64,
    /// When the server accepted it.
    pub ingested_at: DateTime<Utc>,
}

/// Rows one page of sessions, error groups, error occurrences, or timeline
/// events shows; one more is read to know whether `next_cursor` is set.
pub const RUM_PAGE_ROWS: usize = 50;

/// Rows a slow-page or slow-request preview shows; previews are not paged.
pub const RUM_PREVIEW_ROWS: usize = 10;

/// Summary of one session's events received in the selected range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumSessionSummary {
    /// The session.
    pub session_id: Uuid,
    /// Earliest client time of its events in range; not the session start.
    pub first_seen: DateTime<Utc>,
    /// Latest client time of its events in range; not the session end.
    pub last_seen: DateTime<Utc>,
    /// Release of its latest event in range.
    pub release: String,
    /// Environment of its latest event in range.
    pub environment: String,
    /// View events in range.
    pub views: u64,
    /// Error events in range.
    pub errors: u64,
    /// Events in range.
    pub events: u64,
    /// Lowest session sampling rate its events were collected under.
    pub sample_rate: f64,
}

/// One page of sessions with events in a time range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumSessionList {
    /// At most [`RUM_PAGE_ROWS`] sessions, latest `last_seen` first, then by
    /// session id.
    pub sessions: Vec<RumSessionSummary>,
    /// The opaque continuation of this page, present only when more follow.
    pub next_cursor: Option<String>,
}

/// One page of a session's events in a time range, in sequence order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumSessionTimeline {
    /// The session.
    pub session_id: Uuid,
    /// At most [`RUM_PAGE_ROWS`] events, by sequence, client time, then id.
    pub events: Vec<RumStoredEvent>,
    /// The opaque continuation of this page, present only when more follow.
    pub next_cursor: Option<String>,
}

/// Error events with one exact stored type and message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumErrorGroup {
    /// Error constructor name, as stored.
    #[serde(rename = "type")]
    pub error_type: String,
    /// Error message, as stored.
    pub message: String,
    /// Occurrences received in range.
    pub occurrences: u64,
    /// Approximate number of sessions affected; an estimate, not a count.
    pub sessions_estimate: u64,
    /// Latest receipt time of an occurrence.
    pub last_seen: DateTime<Utc>,
}

/// One page of error groups in a time range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumErrorGroupList {
    /// At most [`RUM_PAGE_ROWS`] groups, most occurrences first, then latest
    /// `last_seen`, type, and message.
    pub groups: Vec<RumErrorGroup>,
    /// The opaque continuation of this page, present only when more follow.
    pub next_cursor: Option<String>,
}

/// One occurrence of an error group, without its payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumErrorOccurrence {
    /// The error event, to open.
    pub event_id: Uuid,
    /// When the server accepted it.
    pub ingested_at: DateTime<Utc>,
    /// When the browser recorded it.
    pub client_time: DateTime<Utc>,
    /// Its session.
    pub session_id: Uuid,
    /// Its view, when it had one.
    pub view_id: Option<Uuid>,
    /// The release it was collected under.
    pub release: String,
    /// The environment it was collected under.
    pub environment: String,
}

/// One page of an error group's occurrences in a time range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumErrorOccurrenceList {
    /// At most [`RUM_PAGE_ROWS`] occurrences, latest receipt first, then by
    /// event id.
    pub occurrences: Vec<RumErrorOccurrence>,
    /// The opaque continuation of this page, present only when more follow.
    pub next_cursor: Option<String>,
}

/// One error occurrence with its stack mapping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumErrorDetail {
    /// The stored error event, its original stack preserved.
    pub event: RumStoredEvent,
    /// Its stack mapping.
    pub mapping: RumStackMapping,
}

/// One vital's approximate p75 over each measured view's latest sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumVitalSummary {
    /// The vital.
    pub name: RumVitalName,
    /// Its unit.
    pub unit: RumVitalUnit,
    /// Views with a sample received in range; zero when none was measured.
    pub measured_views: u64,
    /// Approximate 75th percentile of those latest samples; `None` is
    /// unknown, never zero. A measured CLS of zero is `Some(0.0)`.
    pub p75: Option<f64>,
}

/// One bucket of a vital trend: each view's latest sample received in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumVitalPoint {
    /// Bucket start, binned by ingestion time from the range start.
    pub at: DateTime<Utc>,
    /// Views with a sample received in the bucket.
    pub measured_views: u64,
    /// Approximate 75th percentile of those samples, in the vital's unit.
    pub p75: Option<f64>,
}

/// One page name's views and vitals received in range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumPageSummary {
    /// Normalized view name.
    pub page: String,
    /// Views declared in range.
    pub views: u64,
    /// Of those, views with an LCP sample in range.
    pub lcp_views: u64,
    /// Of those, views with an INP sample in range.
    pub inp_views: u64,
    /// Of those, views with a CLS sample in range.
    pub cls_views: u64,
    /// Approximate LCP p75 in milliseconds; `None` is unknown.
    pub lcp_p75_ms: Option<f64>,
    /// Approximate INP p75 in milliseconds; `None` is unknown.
    pub inp_p75_ms: Option<f64>,
    /// Approximate unitless CLS p75; `None` is unknown.
    pub cls_p75: Option<f64>,
}

/// One method and normalized URL's request latency and failures.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumResourceSummary {
    /// Upper-case method.
    pub method: String,
    /// Normalized resource URL.
    pub url: String,
    /// Requests recorded in range.
    pub requests: u64,
    /// Requests without a response or with status ≥ 500.
    pub failures: u64,
    /// `failures` as a percentage of `requests`.
    pub failure_percent: f64,
    /// Approximate 75th percentile duration in milliseconds.
    pub p75_ms: Option<f64>,
}

/// The session sampling rates observed in range; both `None` when no event
/// was received. Sampled data is not total traffic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumSampling {
    /// Lowest observed rate.
    pub min_sample_rate: Option<f64>,
    /// Highest observed rate.
    pub max_sample_rate: Option<f64>,
}

/// A section of a performance read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumPerformanceSection {
    /// The vital tiles.
    Vitals,
    /// The LCP trend.
    LcpTrend,
    /// The INP trend.
    InpTrend,
    /// The CLS trend.
    ClsTrend,
    /// The slow pages.
    Pages,
    /// The slow requests.
    Resources,
    /// The sampling notice.
    Sampling,
}

/// The refusal one performance section was answered with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumPerformanceProblem {
    /// The failed section.
    pub section: RumPerformanceSection,
    /// Its stable problem.
    pub problem: crate::error::WyrdProblem,
}

/// Browser performance in a time range. Each section is either present or
/// named in `problems`; a failed section never fails the others.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumPerformance {
    /// One summary per vital, in [`RumVitalName::ALL`] order.
    pub vitals: Option<Vec<RumVitalSummary>>,
    /// LCP buckets in time order; an absent bucket is unmeasured.
    pub lcp_trend: Option<Vec<RumVitalPoint>>,
    /// INP buckets in time order.
    pub inp_trend: Option<Vec<RumVitalPoint>>,
    /// CLS buckets in time order.
    pub cls_trend: Option<Vec<RumVitalPoint>>,
    /// At most [`RUM_PREVIEW_ROWS`] pages, highest LCP p75 first.
    pub pages: Option<Vec<RumPageSummary>>,
    /// At most [`RUM_PREVIEW_ROWS`] requests, highest p75 first.
    pub resources: Option<Vec<RumResourceSummary>>,
    /// The observed sampling rates.
    pub sampling: Option<RumSampling>,
    /// The sections that failed.
    pub problems: Vec<RumPerformanceProblem>,
}

/// The ingestion-time range of a RUM read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct RumRange {
    /// Inclusive start of ingestion time.
    pub from: DateTime<Utc>,
    /// Exclusive end of ingestion time.
    pub to: DateTime<Utc>,
}

impl RumRange {
    /// Refuses an empty or inverted range.
    ///
    /// # Errors
    /// Returns [`RumContractError`] naming `to` unless it is after `from`.
    pub fn validate(&self) -> Result<(), RumContractError> {
        if self.from >= self.to {
            return Err(RumContractError::new("to", "must be after from"));
        }
        Ok(())
    }
}

/// One page of a paged RUM read over a range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct RumPageQuery {
    /// Inclusive start of ingestion time.
    pub from: DateTime<Utc>,
    /// Exclusive end of ingestion time.
    pub to: DateTime<Utc>,
    /// Only sessions that viewed this exact normalized page name; sessions
    /// reads only.
    #[serde(default)]
    pub page: Option<String>,
    /// The `next_cursor` of the previous page, for the same application,
    /// range, and selection.
    #[serde(default)]
    pub cursor: Option<String>,
}

impl RumPageQuery {
    /// The range this page reads.
    #[must_use]
    pub const fn range(&self) -> RumRange {
        RumRange {
            from: self.from,
            to: self.to,
        }
    }
}

/// One view of the Browser explorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumExplorerTab {
    /// The session list.
    Sessions,
    /// The error groups.
    Errors,
    /// Web Vitals, pages, and request latency.
    Performance,
}

/// One explorer read: an application, optionally the first selector page,
/// one view over one range, an open error group's occurrences, and one open
/// session or error, composed by the server so a page needs one request and
/// one application lookup. Only the requested sections read events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct RumExplorerQuery {
    /// The application; absent means the first one the caller may read.
    #[serde(default)]
    pub app: Option<RumApplicationName>,
    /// Inclusive start of ingestion time.
    pub from: DateTime<Utc>,
    /// Exclusive end of ingestion time.
    pub to: DateTime<Utc>,
    /// The view to read; absent reads none.
    #[serde(default)]
    pub tab: Option<RumExplorerTab>,
    /// Only sessions that viewed this exact normalized page name; needs
    /// `tab=sessions`.
    #[serde(default)]
    pub page: Option<String>,
    /// Continuation of the session list or error groups; needs
    /// `tab=sessions` or `tab=errors`.
    #[serde(default)]
    pub cursor: Option<String>,
    /// The session whose timeline to read.
    #[serde(default)]
    pub session: Option<Uuid>,
    /// Continuation of the open session's timeline; needs `session` and no
    /// `error`.
    #[serde(default)]
    pub event_cursor: Option<String>,
    /// The open error group's exact type; needs `message`.
    #[serde(default)]
    pub error_type: Option<String>,
    /// The open error group's exact message; needs `error_type`.
    #[serde(default)]
    pub message: Option<String>,
    /// Continuation of the open group's occurrences; needs the group.
    #[serde(default)]
    pub occurrence_cursor: Option<String>,
    /// The error event to read; it wins over `session`.
    #[serde(default)]
    pub error: Option<Uuid>,
    /// Whether to include the first page of the application selector.
    #[serde(default)]
    pub applications: bool,
}

impl RumExplorerQuery {
    /// The range every section reads.
    #[must_use]
    pub const fn range(&self) -> RumRange {
        RumRange {
            from: self.from,
            to: self.to,
        }
    }

    /// The open error group, when both halves are named.
    #[must_use]
    pub fn group(&self) -> Option<(&str, &str)> {
        self.error_type.as_deref().zip(self.message.as_deref())
    }

    /// Refuses an empty range and selections without the section they
    /// continue or filter, so no parameter is silently ignored.
    ///
    /// # Errors
    /// Returns [`RumContractError`] naming the offending parameter.
    pub fn validate(&self) -> Result<(), RumContractError> {
        self.range().validate()?;
        let tab = self.tab;
        if self.page.is_some() && tab != Some(RumExplorerTab::Sessions) {
            return Err(RumContractError::new("page", "needs tab=sessions"));
        }
        if self.cursor.is_some()
            && !matches!(tab, Some(RumExplorerTab::Sessions | RumExplorerTab::Errors))
        {
            return Err(RumContractError::new(
                "cursor",
                "needs tab=sessions or tab=errors",
            ));
        }
        if self.event_cursor.is_some() && (self.session.is_none() || self.error.is_some()) {
            return Err(RumContractError::new(
                "event_cursor",
                "needs session and no error",
            ));
        }
        if self.error_type.is_some() != self.message.is_some() {
            return Err(RumContractError::new(
                "error_type",
                "error_type and message are named together",
            ));
        }
        if self.occurrence_cursor.is_some() && self.error_type.is_none() {
            return Err(RumContractError::new(
                "occurrence_cursor",
                "needs error_type and message",
            ));
        }
        Ok(())
    }
}

/// A section of an explorer read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RumExplorerSection {
    /// The named application.
    Application,
    /// The session list.
    Sessions,
    /// The error groups.
    Errors,
    /// The performance summary.
    Performance,
    /// The open error group's occurrences.
    Occurrences,
    /// The open session's timeline.
    Timeline,
    /// The open error.
    Error,
}

/// The refusal one explorer section was answered with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumSectionProblem {
    /// The refused section.
    pub section: RumExplorerSection,
    /// Its stable problem, as the section's own route would return it.
    pub problem: crate::error::WyrdProblem,
}

/// An explorer read's answer. Each requested section is either present or
/// named in `problems`; a refused section never fails the others.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RumExplorer {
    /// The first selector page, when requested.
    pub applications: Option<RumApplicationList>,
    /// The application read; absent when none is named and the caller may
    /// read none, or when it is refused.
    pub application: Option<RumApplication>,
    /// The session list, when that view was requested.
    pub sessions: Option<RumSessionList>,
    /// The error groups, when that view was requested.
    pub errors: Option<RumErrorGroupList>,
    /// The performance summary, when that view was requested.
    pub performance: Option<RumPerformance>,
    /// The open error group's occurrences.
    pub occurrences: Option<RumErrorOccurrenceList>,
    /// The open session's timeline.
    pub timeline: Option<RumSessionTimeline>,
    /// The open error.
    pub error: Option<RumErrorDetail>,
    /// The sections that were refused.
    pub problems: Vec<RumSectionProblem>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn batch() -> serde_json::Value {
        json!({
            "batch_id": "01938f3e-0000-7000-8000-000000000001",
            "release": "1.4.2",
            "environment": "production",
            "sample_rate": 1,
            "sdk": { "name": "wyrd-ai/browser", "version": "0.4.2" },
            "events": [
                {
                    "event_id": "01938f3e-0000-7000-8000-000000000002",
                    "session_id": "01938f3e-0000-7000-8000-000000000003",
                    "view_id": "01938f3e-0000-7000-8000-000000000004",
                    "sequence": 1,
                    "client_time": "2026-11-25T12:00:00Z",
                    "kind": "view",
                    "view": { "name": "/cart", "loading_type": "initial",
                              "vital_support": { "lcp": true, "inp": true, "cls": false } }
                },
                {
                    "event_id": "01938f3e-0000-7000-8000-000000000005",
                    "session_id": "01938f3e-0000-7000-8000-000000000003",
                    "view_id": "01938f3e-0000-7000-8000-000000000004",
                    "sequence": 2,
                    "client_time": "2026-11-25T12:00:01Z",
                    "kind": "vital",
                    "vital": { "name": "LCP", "value": 1200.5, "unit": "ms", "metric_id": "v5-1" }
                }
            ]
        })
    }

    fn parse(value: serde_json::Value) -> Result<(), String> {
        let batch: RumBatch = serde_json::from_value(value).map_err(|error| error.to_string())?;
        batch.validate().map_err(|error| error.field)
    }

    /// Proves an error names the build debug id of each stack file, bounded
    /// in count, and decodes without them.
    ///
    /// # Panics
    /// Panics when debug ids decode or bound differently.
    #[test]
    fn error_debug_ids_are_bounded() {
        let error = |debug_ids: serde_json::Value| {
            let mut value = batch();
            value["events"][1] = json!({
                "event_id": "01938f3e-0000-7000-8000-000000000006",
                "session_id": "01938f3e-0000-7000-8000-000000000003",
                "sequence": 3,
                "client_time": "2026-11-25T12:00:02Z",
                "kind": "error",
                "error": { "source": "error", "type": "TypeError", "message": "x",
                           "stack": "at f (https://shop.example/app.js:1:2)",
                           "debug_ids": debug_ids }
            });
            value
        };
        assert_eq!(
            parse(error(
                json!({ "https://shop.example/app.js": "01938f3e-0000-7000-8000-0000000000aa" })
            )),
            Ok(())
        );
        let many: serde_json::Map<String, serde_json::Value> = (0..=MAX_DEBUG_IDS)
            .map(|n| (format!("https://shop.example/{n}.js"), json!(Uuid::nil())))
            .collect();
        assert_eq!(
            parse(error(serde_json::Value::Object(many))),
            Err("events[1].error.debug_ids".to_owned())
        );
        let mut absent = error(json!({}));
        absent["events"][1]["error"]
            .as_object_mut()
            .expect("error object")
            .remove("debug_ids");
        assert_eq!(parse(absent), Ok(()));
    }

    /// Proves a well-formed browser batch decodes and validates.
    ///
    /// # Panics
    /// Panics when the fixture is refused.
    #[test]
    fn a_browser_batch_validates() {
        assert_eq!(parse(batch()), Ok(()));
    }

    /// Proves the boundary refuses each malformed field by name.
    ///
    /// # Panics
    /// Panics when a malformed batch is accepted or names another field.
    #[test]
    fn malformed_batches_are_refused_by_field() {
        let cases: [(&str, serde_json::Value, &str); 6] = [
            (
                "/batch_id",
                json!("01938f3e-0000-4000-8000-000000000001"),
                "batch_id",
            ),
            ("/sample_rate", json!(0), "sample_rate"),
            (
                "/events/1/vital/unit",
                json!("unitless"),
                "events[1].vital.unit",
            ),
            (
                "/events/1/event_id",
                json!("01938f3e-0000-7000-8000-000000000002"),
                "events[1].event_id",
            ),
            ("/events/0/view/name", json!(""), "events[0].view.name"),
            ("/release", json!("x".repeat(MAX_TOKEN + 1)), "release"),
        ];
        for (pointer, value, field) in cases {
            let mut document = batch();
            *document.pointer_mut(pointer).expect("fixture path") = value;
            assert_eq!(parse(document), Err(field.to_owned()), "{pointer}");
        }
        let mut foreign = batch();
        foreign["tenant"] = json!("other");
        assert!(parse(foreign).is_err(), "unknown batch fields are refused");
        let mut empty = batch();
        empty["events"] = json!([]);
        assert_eq!(parse(empty), Err("events".to_owned()));
    }

    /// Proves a resource's trace context must be complete lowercase hex.
    ///
    /// # Panics
    /// Panics when partial or malformed trace context is accepted.
    #[test]
    fn trace_context_is_complete_hex() {
        let resource = |trace: serde_json::Value, span: serde_json::Value| {
            let mut document = batch();
            document["events"][1] = json!({
                "event_id": "01938f3e-0000-7000-8000-000000000006",
                "session_id": "01938f3e-0000-7000-8000-000000000003",
                "view_id": null,
                "sequence": 3,
                "client_time": "2026-11-25T12:00:02Z",
                "kind": "resource",
                "resource": { "initiator": "fetch", "method": "GET", "url": "/api/items",
                              "status_code": 200, "duration_ms": 12.0, "outcome": "ok",
                              "trace_id": trace, "span_id": span }
            });
            parse(document)
        };
        assert_eq!(resource(json!(null), json!(null)), Ok(()));
        assert_eq!(
            resource(
                json!("4bf92f3577b34da6a3ce929d0e0e4736"),
                json!("00f067aa0ba902b7")
            ),
            Ok(())
        );
        assert!(resource(json!("4bf92f3577b34da6a3ce929d0e0e4736"), json!(null)).is_err());
        assert!(resource(json!("0".repeat(32)), json!("00f067aa0ba902b7")).is_err());
        assert!(
            resource(
                json!("4BF92F3577B34DA6A3CE929D0E0E4736"),
                json!("00f067aa0ba902b7")
            )
            .is_err()
        );
    }

    /// Proves an explorer read refuses each selection whose section is not
    /// requested, so no continuation or filter is silently ignored.
    ///
    /// # Panics
    /// Panics when an orphaned selection is accepted or names another field.
    #[test]
    fn explorer_selections_need_their_sections() {
        let refused = |query: serde_json::Value| {
            let mut base = json!({ "from": "2026-11-25T00:00:00Z", "to": "2026-11-26T00:00:00Z" });
            base.as_object_mut()
                .expect("object")
                .extend(query.as_object().expect("object").clone());
            serde_json::from_value::<RumExplorerQuery>(base)
                .expect("query decodes")
                .validate()
                .err()
                .map(|error| error.field)
        };
        assert_eq!(
            refused(json!({ "tab": "sessions", "page": "/cart", "cursor": "x" })),
            None
        );
        assert_eq!(
            refused(json!({ "tab": "errors", "error_type": "E", "message": "m",
                            "occurrence_cursor": "x", "error": Uuid::nil() })),
            None
        );
        assert_eq!(
            refused(json!({ "session": Uuid::nil(), "event_cursor": "x" })),
            None
        );
        let cases = [
            (json!({ "to": "2026-11-25T00:00:00Z" }), "to"),
            (json!({ "tab": "errors", "page": "/cart" }), "page"),
            (json!({ "tab": "performance", "cursor": "x" }), "cursor"),
            (json!({ "cursor": "x" }), "cursor"),
            (json!({ "event_cursor": "x" }), "event_cursor"),
            (
                json!({ "session": Uuid::nil(), "error": Uuid::nil(), "event_cursor": "x" }),
                "event_cursor",
            ),
            (json!({ "error_type": "E" }), "error_type"),
            (json!({ "message": "m" }), "error_type"),
            (json!({ "occurrence_cursor": "x" }), "occurrence_cursor"),
        ];
        for (query, field) in cases {
            assert_eq!(refused(query.clone()), Some(field.to_owned()), "{query}");
        }
        let limit =
            json!({ "from": "2026-11-25T00:00:00Z", "to": "2026-11-26T00:00:00Z", "limit": 10 });
        assert!(
            serde_json::from_value::<RumExplorerQuery>(limit).is_err(),
            "limit is not accepted"
        );
    }

    /// Proves source artifacts need a path or debug id and a URL path.
    ///
    /// # Panics
    /// Panics when an unidentifiable artifact is accepted.
    #[test]
    fn source_artifacts_need_an_exact_identity() {
        let identity = |path: Option<&str>, debug: Option<Uuid>| RumSourceArtifactIdentity {
            release: "1.4.2".to_owned(),
            minified_path: path.map(str::to_owned),
            debug_id: debug,
        };
        assert!(identity(Some("/assets/app.js"), None).validate().is_ok());
        assert!(identity(None, Some(Uuid::now_v7())).validate().is_ok());
        assert!(identity(None, None).validate().is_err());
        assert!(
            identity(Some("https://cdn.example.com/app.js"), None)
                .validate()
                .is_err()
        );
        assert!(identity(Some("assets/app.js"), None).validate().is_err());
    }
}
