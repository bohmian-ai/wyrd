//! Short-link authorization, persistence, and bounded background cleanup.
//!
//! Only explicit Share actions insert rows; ordinary navigation performs zero
//! reads or writes. Targets use closed, route-specific [`ShortLinkTarget`]
//! contracts validated before persistence and reauthorized (including exact
//! pinned saved-asset revisions) before returning target state, so a denied,
//! expired, or wrong-tenant caller never sees literal filter text.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::{Action, Permission, PermissionScope, PermissionVerdict, Resource};
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit::audit_event;
use wyrd_server_foundation::ServerPostgres;
use wyrd_spec::analytics::AnalyticsAssetKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::observe::ObserveSignalKind;
use wyrd_spec::short_link::{
    CreateShortLinkRequest, CreateShortLinkResponse, DEFAULT_SHORT_LINK_TTL_SECS,
    ExecutionShortLinkState, MAX_SHORT_LINK_STATE_BYTES, ObserveShortLinkState,
    QueryShortLinkState, ResolvedShortLink, ShortLinkRouteKind, ShortLinkTarget, TraceOriginTab,
    TraceShortLinkState,
};
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_sql::queries::short_links::{
    insert_short_link, reap_expired_short_links, resolve_short_link,
};

use crate::analytics::Analytics;
use crate::observe::sql::{GroupKey, MetricTarget, ObserveSelection, invalid};
use crate::query::validate_range;
use crate::state::AnalyticsState;

/// Default batch size for periodic expired short-link cleanup.
pub const DEFAULT_CLEANUP_BATCH_SIZE: i64 = 500;

/// Default interval between periodic expired short-link cleanup ticks.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(300);

/// Environment variable configuring fixed short-link expiry in seconds.
const TTL_ENV: &str = "WYRD_SHORT_LINK_TTL_SECS";

/// Saved asset kinds a Home or Dashboard link may pin.
const DASHBOARDS: &[AnalyticsAssetKind] = &[AnalyticsAssetKind::Dashboard];

/// Saved asset kinds a Query link may pin.
const QUERIES: &[AnalyticsAssetKind] = &[AnalyticsAssetKind::Query, AnalyticsAssetKind::Chart];

/// Tenant-scoped short-link owner for one authenticated caller.
pub struct ShortLinks<'a> {
    /// Server state holding the link store, permission check and audit outbox.
    state: &'a AnalyticsState,
    /// Caller whose tenant and grants every link is checked against.
    caller: &'a Caller,
}

impl<'a> ShortLinks<'a> {
    /// Construct a short-link owner bound to `state` and `caller`.
    #[must_use]
    pub const fn new(state: &'a AnalyticsState, caller: &'a Caller) -> Self {
        Self { state, caller }
    }

    /// Create one tenant-scoped short link for an explicit Share action.
    ///
    /// # Errors
    /// Returns `WyrdError::Validation` for oversized or malformed target state,
    /// `WyrdError::PermissionDeniedRbac` or `WyrdError::NotFound` when the
    /// caller cannot access the shared route/asset revision, or
    /// `WyrdError::Internal` on database failure.
    pub async fn create(
        &self,
        request: CreateShortLinkRequest,
    ) -> Result<CreateShortLinkResponse, WyrdError> {
        let target = request.target;
        validate_target(&target)?;
        let serialized = encode_target(&target)?;
        let route_kind = target.route_kind();
        self.authorize_target(&target, "short_link.create").await?;

        let ttl_secs = self.state.short_link_ttl_secs();
        let link_id = generate_link_id();
        let mut conn = self
            .state
            .postgres
            .tenant_conn(self.caller.data_tenant_id)
            .await
            .map_err(db_error)?;
        let row = insert_short_link(
            &mut conn,
            self.caller.data_tenant_id,
            &link_id,
            route_kind.as_str(),
            &serialized,
            self.caller.principal.id,
            ttl_secs,
        )
        .await
        .map_err(db_error)?;
        conn.commit().await.map_err(db_error)?;

        Ok(CreateShortLinkResponse {
            link_id: row.link_id,
            route_kind,
            created_at: row.created_at,
            expires_at: row.expires_at,
        })
    }

    /// Resolve one unexpired tenant-scoped short link after reauthorizing the
    /// requesting caller for the exact target and pinned asset revision.
    ///
    /// Returns a not-found error when absent, wrong-tenant (enforced by forced
    /// RLS), or expired (`expires_at <= statement_timestamp()`), and refuses
    /// unauthorized callers without disclosing literal filters.
    ///
    /// # Errors
    /// Returns `WyrdError::NotFound` when missing/expired,
    /// `WyrdError::PermissionDeniedRbac` when denied, or `WyrdError::Internal`
    /// on database failure or for a stored target that no longer validates,
    /// whose contents the error never repeats.
    pub async fn resolve(&self, link_id: &str) -> Result<ResolvedShortLink, WyrdError> {
        if !(8..=64).contains(&link_id.len())
            || !link_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(WyrdError::NotFound {
                message: "short link not found".to_owned(),
                details: json!({}),
            });
        }
        let mut conn = self
            .state
            .postgres
            .tenant_conn(self.caller.data_tenant_id)
            .await
            .map_err(db_error)?;
        let Some(row) = resolve_short_link(&mut conn, self.caller.data_tenant_id, link_id)
            .await
            .map_err(db_error)?
        else {
            return Err(WyrdError::NotFound {
                message: "short link not found or expired".to_owned(),
                details: json!({}),
            });
        };
        conn.commit().await.map_err(db_error)?;

        let route_kind =
            ShortLinkRouteKind::from_db(&row.route_kind).ok_or_else(|| WyrdError::Internal {
                message: "stored short link has unknown route kind".to_owned(),
                details: json!({}),
            })?;
        let target: ShortLinkTarget =
            serde_json::from_value(row.target_state).map_err(|_| WyrdError::Internal {
                message: "stored short link target failed schema decoding".to_owned(),
                details: json!({}),
            })?;
        if target.route_kind() != route_kind {
            return Err(WyrdError::Internal {
                message: "stored short link route kind disagrees with target payload".to_owned(),
                details: json!({}),
            });
        }
        self.authorize_target(&target, "short_link.resolve").await?;
        validate_target(&target).map_err(|_| WyrdError::Internal {
            message: "stored short link target failed validation".to_owned(),
            details: json!({}),
        })?;

        Ok(ResolvedShortLink {
            link_id: row.link_id,
            route_kind,
            target,
            created_at: row.created_at,
            expires_at: row.expires_at,
        })
    }

    /// Authorize the caller for `target` and any pinned saved analytics asset
    /// revision before persisting or disclosing `target`, auditing the route
    /// permission decision as `operation`.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without the route's read
    /// permission, the asset owner's refusal when the pinned revision is
    /// missing or unreadable, and [`WyrdError::Validation`] when the asset is
    /// not of a kind the route opens.
    async fn authorize_target(
        &self,
        target: &ShortLinkTarget,
        operation: &str,
    ) -> Result<(), WyrdError> {
        let route_kind = target.route_kind();
        let required = match route_kind {
            ShortLinkRouteKind::Verify | ShortLinkRouteKind::Execution => Some(Permission {
                resource: Resource::Executions,
                action: Action::Read,
                scope: PermissionScope::All,
            }),
            ShortLinkRouteKind::Observe | ShortLinkRouteKind::Trace | ShortLinkRouteKind::Query => {
                Some(Permission {
                    resource: Resource::BifrostQuery,
                    action: Action::Read,
                    scope: PermissionScope::All,
                })
            }
            ShortLinkRouteKind::Home | ShortLinkRouteKind::Dashboard => None,
        };
        if let Some(permission) = required {
            let verdict = self
                .state
                .auth
                .permission_check
                .check(&self.caller.principal, &permission);
            let allowed = verdict == PermissionVerdict::Allow;
            self.state.bifrost.scribe_outbox().stage(
                self.caller.data_tenant_id,
                audit_event(
                    self.caller,
                    operation,
                    &format!("short_link/{}", route_kind.as_str()),
                    &permission.to_string(),
                    if allowed {
                        AuditOutcome::Allowed
                    } else {
                        AuditOutcome::Denied
                    },
                ),
            );
            if !allowed {
                return Err(WyrdError::PermissionDeniedRbac {
                    message: format!("permission `{permission}` is required to access this link"),
                    details: json!({ "permission": permission.to_string() }),
                });
            }
        }

        let pinned: Option<(Uuid, u32, &[AnalyticsAssetKind])> = match target {
            ShortLinkTarget::Dashboard(link) => {
                Some((link.dashboard_id, link.revision, DASHBOARDS))
            }
            ShortLinkTarget::Home(link) => link
                .dashboard_id
                .zip(link.revision)
                .map(|(id, revision)| (id, revision, DASHBOARDS)),
            ShortLinkTarget::Query(QueryShortLinkState::Saved {
                asset_id, revision, ..
            }) => Some((*asset_id, *revision, QUERIES)),
            ShortLinkTarget::Query(QueryShortLinkState::Draft { .. })
            | ShortLinkTarget::Verify(_)
            | ShortLinkTarget::Observe(_)
            | ShortLinkTarget::Trace(_)
            | ShortLinkTarget::Execution(_) => None,
        };
        if let Some((id, revision, kinds)) = pinned {
            let asset = Analytics::new(self.state, self.caller)
                .get(id, Some(revision))
                .await
                .map_err(WyrdError::from)?;
            if !kinds.contains(&asset.summary.kind) {
                return Err(invalid(
                    "target",
                    "the pinned saved asset is not of a kind this route opens",
                ));
            }
        }
        Ok(())
    }
}

/// Bounded background worker that reaps expired short links safely across
/// replicas using the tenant-leading expiry index until `shutdown` fires.
pub async fn short_link_cleanup_worker(postgres: Arc<ServerPostgres>, shutdown: CancellationToken) {
    let Some(operator) = postgres.operator_pool() else {
        tracing::debug!("short_link cleanup worker skipped: no operator pool");
        return;
    };
    let mut interval = tokio::time::interval(CLEANUP_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                tracing::debug!("short_link cleanup worker shutting down");
                return;
            }
            _ = interval.tick() => {
                match reap_expired_short_links(&operator, DEFAULT_CLEANUP_BATCH_SIZE).await {
                    Ok(deleted) if deleted > 0 => {
                        tracing::info!(deleted, "reaped expired short links");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "short link cleanup tick failed");
                    }
                }
            }
        }
    }
}

/// Read the deployment-configured short-link TTL in seconds, defaulting to
/// [`DEFAULT_SHORT_LINK_TTL_SECS`] (30 days).
pub(crate) fn configured_ttl_secs() -> i64 {
    parse_ttl_secs(std::env::var(TTL_ENV).ok().as_deref())
}

/// Parse a raw short-link TTL string in seconds, falling back to
/// [`DEFAULT_SHORT_LINK_TTL_SECS`] when absent or out of range.
pub(crate) fn parse_ttl_secs(raw: Option<&str>) -> i64 {
    raw.and_then(|v| v.parse::<i64>().ok())
        .map_or(DEFAULT_SHORT_LINK_TTL_SECS, validate_ttl_secs)
}

/// Validate a configured short-link TTL in seconds against the supported
/// `[1, 365 days]` bounds, falling back to [`DEFAULT_SHORT_LINK_TTL_SECS`].
pub(crate) fn validate_ttl_secs(secs: i64) -> i64 {
    if (1..=365 * 24 * 60 * 60).contains(&secs) {
        secs
    } else {
        DEFAULT_SHORT_LINK_TTL_SECS
    }
}

/// Generate a 128-bit random URL-safe opaque short-link identifier (22 chars).
fn generate_link_id() -> String {
    let bytes = Uuid::new_v4();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes.as_bytes())
}

/// Require that a range is given whole and in order, or not at all.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a one-sided, empty or inverted range.
fn check_paired_range(
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> Result<(), WyrdError> {
    match (from, to) {
        (None, None) => Ok(()),
        (Some(from), Some(to)) => validate_range(from, to),
        _ => Err(invalid("from", "`from` and `to` are given together")),
    }
}

/// Require a hex identity of `length` characters.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming `field` otherwise.
fn check_hex(field: &str, value: &str, length: usize) -> Result<(), WyrdError> {
    if value.len() != length || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(
            field,
            format!("`{field}` must be a {length}-character hex identifier"),
        ));
    }
    Ok(())
}

/// Require that `value` is absent or not blank.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming `field` for blank text.
fn check_not_blank(field: &str, value: Option<&str>) -> Result<(), WyrdError> {
    if value.is_some_and(|value| value.trim().is_empty()) {
        return Err(invalid(field, format!("`{field}` must not be blank")));
    }
    Ok(())
}

/// Require that `value` is absent or one of `allowed`.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming `field` for any other value.
fn check_one_of(field: &str, value: Option<&str>, allowed: &[&str]) -> Result<(), WyrdError> {
    if value.is_some_and(|value| !allowed.contains(&value)) {
        return Err(invalid(
            field,
            format!("`{field}` must be one of {}", allowed.join(", ")),
        ));
    }
    Ok(())
}

/// Require that a pinned revision is a stored one: revisions start at 1.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for revision zero.
fn check_revision(revision: u32) -> Result<(), WyrdError> {
    if revision < 1 {
        return Err(invalid("revision", "`revision` must be >= 1"));
    }
    Ok(())
}

/// Validate everything `target` promises on its own, before it is stored and
/// again before it is disclosed. What the caller may open is
/// [`ShortLinks::authorize_target`]'s to decide.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming the first field at fault, or the
/// predicate refusal of a Trace link's originating filters.
fn validate_target(target: &ShortLinkTarget) -> Result<(), WyrdError> {
    match target {
        ShortLinkTarget::Verify(link) => check_paired_range(link.from, link.to),
        ShortLinkTarget::Observe(link) => validate_observe(link),
        ShortLinkTarget::Trace(link) => validate_trace(link),
        ShortLinkTarget::Execution(link) => validate_execution(link),
        ShortLinkTarget::Home(link) => {
            check_paired_range(link.from, link.to)?;
            match (link.dashboard_id, link.revision) {
                (None, None) => Ok(()),
                (Some(_), Some(revision)) => check_revision(revision),
                _ => Err(invalid(
                    "revision",
                    "`dashboard_id` and `revision` must be supplied together",
                )),
            }
        }
        ShortLinkTarget::Query(link) => {
            let range = match link {
                QueryShortLinkState::Draft { sql, range } => {
                    check_not_blank("sql", Some(sql.as_str()))?;
                    range
                }
                QueryShortLinkState::Saved {
                    revision, range, ..
                } => {
                    check_revision(*revision)?;
                    range
                }
            };
            range.map_or(Ok(()), |range| validate_range(range.from, range.to))
        }
        ShortLinkTarget::Dashboard(link) => {
            check_revision(link.revision)?;
            check_paired_range(link.from, link.to)
        }
    }
}

/// Validate a shared Observe explorer.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a one-sided or inverted range, an
/// unknown tab, a metric identity contradicting itself or the metric, a
/// repeated grouping key, a blank selection or a malformed RUM session, and
/// `WYRD_VALA_400_QUERY_INVALID_SQL` for an ineligible grouping key.
fn validate_observe(link: &ObserveShortLinkState) -> Result<(), WyrdError> {
    check_paired_range(link.from, link.to)?;
    check_one_of(
        "tab",
        link.tab.as_deref(),
        &["overview", "logs", "traces", "spans", "metrics", "rum"],
    )?;
    MetricTarget::resolve(link.metric.as_deref(), link.metric_identity.as_ref())?;
    GroupKey::parse_all(&link.group_by)?;
    check_not_blank(
        "log.row_id",
        link.log.as_ref().map(|log| log.row_id.as_str()),
    )?;
    check_one_of(
        "rum_tab",
        link.rum_tab.as_deref(),
        &["sessions", "errors", "performance"],
    )?;
    if link
        .rum_session
        .as_deref()
        .is_some_and(|session| Uuid::try_parse(session).is_err())
    {
        return Err(invalid("rum_session", "`rum_session` must be a UUID"));
    }
    for (field, value) in [
        ("cursor", &link.cursor),
        ("rum_app", &link.rum_app),
        ("rum_cursor", &link.rum_cursor),
        ("rum_event_cursor", &link.rum_event_cursor),
        ("rum_occurrence_cursor", &link.rum_occurrence_cursor),
    ] {
        check_not_blank(field, value.as_deref())?;
    }
    Ok(())
}

/// Validate a shared Trace view and the search it was opened from.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a malformed trace or span identity, a
/// blank log row, or an originating range or filter its search would refuse,
/// and `WYRD_VALA_400_QUERY_INVALID_SQL` for an originating predicate that
/// does not compile.
fn validate_trace(link: &TraceShortLinkState) -> Result<(), WyrdError> {
    check_hex("trace_id", &link.trace_id, 32)?;
    if let Some(span_id) = link.span_id.as_deref() {
        check_hex("span_id", span_id, 16)?;
    }
    check_not_blank(
        "log.row_id",
        link.log.as_ref().map(|log| log.row_id.as_str()),
    )?;
    if let Some(origin) = &link.origin {
        validate_range(origin.from, origin.to)?;
        let signal = match origin.tab {
            TraceOriginTab::Traces => ObserveSignalKind::Traces,
            TraceOriginTab::Spans => ObserveSignalKind::Spans,
        };
        ObserveSelection::parse(signal, &origin.filters)?;
        check_not_blank("origin.cursor", origin.cursor.as_deref())?;
    }
    Ok(())
}

/// Validate a shared Execution inspection.
///
/// # Errors
/// Returns [`WyrdError::Validation`] naming the first malformed selection,
/// coordinate, publication path or cursor.
fn validate_execution(link: &ExecutionShortLinkState) -> Result<(), WyrdError> {
    if let Some(req) = link.requirement.as_deref()
        && wyrd_spec::verification::TaskId::new(req).is_err()
    {
        return Err(invalid(
            "requirement",
            "`requirement` must be a valid identifier",
        ));
    }
    if let Some(inv) = link.invocation.as_ref()
        && inv.attempt < 1
    {
        return Err(invalid(
            "invocation.attempt",
            "`invocation.attempt` must be >= 1",
        ));
    }
    if let Some(pub_sel) = link.publication.as_ref() {
        if pub_sel.producer.attempt < 1 {
            return Err(invalid(
                "publication.producer.attempt",
                "`publication.producer.attempt` must be >= 1",
            ));
        }
        if let Some(path) = pub_sel.path.as_deref()
            && (path.is_empty()
                || path.starts_with('/')
                || path
                    .split('/')
                    .any(|seg| seg.is_empty() || seg == "." || seg == ".."))
        {
            return Err(invalid(
                "publication.path",
                "`publication.path` must be a safe relative path",
            ));
        }
    }
    if let Some(finding) = link.finding.as_deref()
        && (finding.is_empty() || finding.len() > 512)
    {
        return Err(invalid(
            "finding",
            "`finding` must be between 1 and 512 bytes",
        ));
    }
    if let Some(slot) = link.slot.as_deref()
        && wyrd_spec::ids::SlotName::new(slot).is_err()
    {
        return Err(invalid("slot", "`slot` must be a valid slot name"));
    }
    for (field, cursor) in [
        ("inv_cursor", link.inv_cursor.as_deref()),
        ("pub_cursor", link.pub_cursor.as_deref()),
        ("feedback_cursor", link.feedback_cursor.as_deref()),
    ] {
        if let Some(cur) = cursor
            && (cur.is_empty() || cur.len() > 2048)
        {
            return Err(invalid(
                field,
                format!("`{field}` must be between 1 and 2048 bytes"),
            ));
        }
    }
    Ok(())
}

/// Encode `target` for storage within the state byte bound.
///
/// # Errors
/// Returns [`WyrdError::Validation`] when it is too large, and
/// [`WyrdError::Internal`] when it does not serialize.
fn encode_target(target: &ShortLinkTarget) -> Result<serde_json::Value, WyrdError> {
    let serialized = serde_json::to_value(target).map_err(|error| WyrdError::Internal {
        message: format!("failed to serialize short link target: {error}"),
        details: json!({}),
    })?;
    let bytes = serialized.to_string().len();
    if bytes > MAX_SHORT_LINK_STATE_BYTES {
        return Err(WyrdError::Validation {
            message: format!(
                "short link target exceeds {MAX_SHORT_LINK_STATE_BYTES} bytes ({bytes} bytes)"
            ),
            details: json!({ "field": "target", "max_bytes": MAX_SHORT_LINK_STATE_BYTES }),
        });
    }
    Ok(serialized)
}

/// The internal error of a failed link store operation.
fn db_error(error: impl std::fmt::Display) -> WyrdError {
    WyrdError::Internal {
        message: format!("short link persistence failed: {error}"),
        details: json!({}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves the configured expiry is honored within its bounds and falls
    /// back to the default outside them.
    ///
    /// # Panics
    /// Panics when an unusable expiry is accepted.
    #[test]
    fn ttl_parsing_honors_configured_seconds_and_bounds() {
        assert_eq!(parse_ttl_secs(None), DEFAULT_SHORT_LINK_TTL_SECS);
        assert_eq!(parse_ttl_secs(Some("120")), 120);
        assert_eq!(parse_ttl_secs(Some("0")), DEFAULT_SHORT_LINK_TTL_SECS);
        assert_eq!(parse_ttl_secs(Some("-5")), DEFAULT_SHORT_LINK_TTL_SECS);
        assert_eq!(parse_ttl_secs(Some("abc")), DEFAULT_SHORT_LINK_TTL_SECS);
    }

    /// Proves each route's incomplete or contradictory state is refused, and
    /// its complete form accepted.
    ///
    /// # Panics
    /// Panics when a malformed target validates or a valid one is refused.
    #[test]
    fn targets_validate_their_route_contract() {
        let id = Uuid::nil();
        let trace = "0af7651916cd43dd8448eb211c80319c";
        let (from, to) = ("2026-12-01T00:00:00Z", "2026-12-01T01:00:00Z");
        let origin = |from: &str, to: &str, filters: serde_json::Value| {
            json!({ "route_kind": "trace", "trace_id": trace, "origin": {
                "tab": "spans", "from": from, "to": to, "filters": filters,
                "sort": "start_time", "dir": "desc"
            } })
        };
        let check = |target: &serde_json::Value| {
            validate_target(&serde_json::from_value(target.clone()).expect("decodes"))
        };
        for valid in [
            json!({ "route_kind": "query", "source": "draft", "sql": "SELECT 1" }),
            json!({ "route_kind": "query", "source": "saved", "asset_id": id, "revision": 1 }),
            json!({ "route_kind": "observe", "tab": "rum", "rum_tab": "errors", "from": from, "to": to }),
            json!({ "route_kind": "observe", "metric": "m", "group_by": ["service_name", "attributes.region"] }),
            origin(from, to, json!({ "statuses": ["ERROR"] })),
        ] {
            check(&valid).unwrap_or_else(|error| panic!("{valid}: {error}"));
        }
        for malformed in [
            json!({ "route_kind": "query", "source": "draft", "sql": " " }),
            json!({ "route_kind": "query", "source": "draft", "sql": "SELECT 1", "range": { "from": to, "to": from } }),
            json!({ "route_kind": "query", "source": "saved", "asset_id": id, "revision": 0 }),
            json!({ "route_kind": "verify", "from": from }),
            json!({ "route_kind": "home", "dashboard_id": id }),
            json!({ "route_kind": "dashboard", "dashboard_id": id, "revision": 0 }),
            json!({ "route_kind": "observe", "tab": "profiles" }),
            json!({ "route_kind": "observe", "group_by": ["service_name", "service_name"] }),
            json!({ "route_kind": "observe", "group_by": [""] }),
            json!({ "route_kind": "observe", "rum_session": "not-a-uuid" }),
            json!({ "route_kind": "trace", "trace_id": "short" }),
            origin(to, from, json!({})),
            origin(from, to, json!({ "statuses": ["BROKEN"] })),
        ] {
            assert!(check(&malformed).is_err(), "{malformed}");
        }
    }
}
