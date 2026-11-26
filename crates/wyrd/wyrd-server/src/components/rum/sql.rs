//! The Bifrost statements behind every RUM read.
//!
//! Each read issues exactly one statement, which the return types fix: one
//! per sessions list, timeline, error list, error detail, and performance
//! summary. Every statement selects
//! one application's rows of `bifrost.rum.events` inside an ingestion-time
//! range, so Bifrost prunes hourly partitions and Bloom-filters the
//! application, and every breakdown aggregates in SQL with exact percentiles.

use chrono::SecondsFormat;
use uuid::Uuid;
use wyrd_spec::rum::{MAX_SAMPLE_RATES, RumRange};

use crate::verification::drift::ObservationWindow;

/// Fully qualified name of the event table.
pub(super) const EVENTS: &str = "bifrost.rum.events";

/// Most events a session timeline returns; the SDK ends a session after four
/// hours, so this bounds a timeline without truncating a real session.
pub(super) const TIMELINE_LIMIT: u32 = 10_000;

/// The statements of one application's reads over one range.
pub(super) struct RumSql {
    /// The pruning predicate every statement carries.
    scope: String,
    /// The validated row limit.
    limit: u32,
}

impl RumSql {
    /// Statements over `application_id`'s events in `range`, returning at
    /// most `limit` rows each.
    pub(super) fn new(application_id: Uuid, range: &RumRange, limit: u32) -> Self {
        let instant = |at: chrono::DateTime<chrono::Utc>| {
            ObservationWindow::text(&at.to_rfc3339_opts(SecondsFormat::Micros, true))
        };
        Self {
            scope: format!(
                "application_id = {} AND ingested_at >= {} AND ingested_at < {}",
                ObservationWindow::text(&application_id.to_string()),
                instant(range.from),
                instant(range.to),
            ),
            limit,
        }
    }

    /// One row per session, most recent first.
    pub(super) fn sessions(&self) -> String {
        format!(
            "SELECT session_id, min(client_time) AS started_at, max(client_time) AS ended_at, \
                    max(release) AS release, max(environment) AS environment, \
                    sum(CASE WHEN kind = 'view' THEN 1 ELSE 0 END) AS views, \
                    sum(CASE WHEN kind = 'error' THEN 1 ELSE 0 END) AS errors, \
                    count(*) AS events, min(sample_rate) AS sample_rate \
             FROM {EVENTS} WHERE {} GROUP BY session_id ORDER BY ended_at DESC LIMIT {}",
            self.scope, self.limit
        )
    }

    /// Every stored event of `session_id`, in sequence order.
    pub(super) fn timeline(&self, session_id: Uuid) -> String {
        format!(
            "SELECT event, release, environment, sample_rate, ingested_at FROM {EVENTS} \
             WHERE {} AND session_id = {} ORDER BY sequence, client_time LIMIT {TIMELINE_LIMIT}",
            self.scope,
            ObservationWindow::text(&session_id.to_string())
        )
    }

    /// Errors grouped by type and message, most frequent first.
    pub(super) fn error_groups(&self) -> String {
        format!(
            "SELECT error_type, message, count(*) AS occurrences, \
                    count(DISTINCT session_id) AS sessions, max(ingested_at) AS last_seen, \
                    max(event_id) AS latest_event_id \
             FROM {EVENTS} WHERE {} AND kind = 'error' \
             GROUP BY error_type, message ORDER BY occurrences DESC, last_seen DESC LIMIT {}",
            self.scope, self.limit
        )
    }

    /// The one error event `event_id`.
    pub(super) fn error(&self, event_id: Uuid) -> String {
        format!(
            "SELECT event, release, environment, sample_rate, ingested_at FROM {EVENTS} \
             WHERE {} AND kind = 'error' AND event_id = {} LIMIT 1",
            self.scope,
            ObservationWindow::text(&event_id.to_string())
        )
    }

    /// The one performance statement, its rows tagged by `section`:
    /// `vital`, the exact p75 of each vital over each view's latest sample;
    /// `coverage`, one row of all views, the views whose browser can measure
    /// each vital, and the count of distinct sampling rates; `rate`, the
    /// lowest [`MAX_SAMPLE_RATES`] distinct rates; and `resource`, the
    /// slowest resources by p75. Every section is bounded: three vitals, one
    /// coverage row, the rate cap, and the row limit.
    pub(super) fn performance(&self) -> String {
        let scope = &self.scope;
        let limit = self.limit;
        let text = "CAST(NULL AS VARCHAR)";
        let int = "CAST(NULL AS BIGINT)";
        let float = "CAST(NULL AS DOUBLE)";
        let columns = "section, name, method, n, lcp, inp, cls, failures, rates, p75, sample_rate";
        format!(
            "SELECT {columns} FROM ( \
             SELECT 'vital' AS section, name, {text} AS method, count(*) AS n, \
                    {int} AS lcp, {int} AS inp, {int} AS cls, {int} AS failures, {int} AS rates, \
                    percentile_cont(0.75) WITHIN GROUP (ORDER BY value) AS p75, \
                    {float} AS sample_rate FROM ( \
                 SELECT name, value, row_number() OVER ( \
                     PARTITION BY view_id, name ORDER BY client_time DESC, sequence DESC \
                 ) AS newest FROM {EVENTS} WHERE {scope} AND kind = 'vital') \
             WHERE newest = 1 GROUP BY name \
             UNION ALL \
             SELECT 'coverage' AS section, {text} AS name, {text} AS method, count(*) AS n, \
                    sum(CASE WHEN vital_support LIKE '%LCP%' THEN 1 ELSE 0 END) AS lcp, \
                    sum(CASE WHEN vital_support LIKE '%INP%' THEN 1 ELSE 0 END) AS inp, \
                    sum(CASE WHEN vital_support LIKE '%CLS%' THEN 1 ELSE 0 END) AS cls, \
                    {int} AS failures, count(DISTINCT sample_rate) AS rates, {float} AS p75, \
                    {float} AS sample_rate \
             FROM {EVENTS} WHERE {scope} AND kind = 'view' \
             UNION ALL \
             SELECT 'rate' AS section, {text} AS name, {text} AS method, {int} AS n, \
                    {int} AS lcp, {int} AS inp, {int} AS cls, {int} AS failures, {int} AS rates, \
                    {float} AS p75, sample_rate FROM ( \
                 SELECT DISTINCT sample_rate FROM {EVENTS} \
                 WHERE {scope} AND kind = 'view' AND sample_rate IS NOT NULL \
                 ORDER BY sample_rate LIMIT {MAX_SAMPLE_RATES}) \
             UNION ALL \
             SELECT 'resource' AS section, name, method, requests AS n, {int} AS lcp, \
                    {int} AS inp, {int} AS cls, failures, {int} AS rates, p75_ms AS p75, \
                    {float} AS sample_rate FROM ( \
                 SELECT name, method, count(*) AS requests, \
                        sum(CASE WHEN outcome <> 'ok' OR status_code >= 500 THEN 1 ELSE 0 END) \
                            AS failures, \
                        percentile_cont(0.75) WITHIN GROUP (ORDER BY duration_ms) AS p75_ms \
                 FROM {EVENTS} WHERE {scope} AND kind = 'resource' \
                 GROUP BY name, method ORDER BY p75_ms DESC LIMIT {limit}))"
        )
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};

    use super::*;

    /// Proves every RUM read issues exactly one statement, pruned by
    /// application and ingestion range, with every unaggregated or
    /// open-ended grouped section bounded by a LIMIT, and aggregated in SQL
    /// rather than fetched for aggregation elsewhere.
    ///
    /// # Panics
    /// Panics when a statement lacks its pruning predicate, bound, or
    /// in-SQL aggregate.
    #[test]
    fn every_read_is_few_pruned_bounded_statements() {
        let application = Uuid::now_v7();
        let range = RumRange {
            from: Utc
                .with_ymd_and_hms(2026, 11, 25, 0, 0, 0)
                .single()
                .expect("valid"),
            to: Utc
                .with_ymd_and_hms(2026, 11, 26, 0, 0, 0)
                .single()
                .expect("valid"),
            limit: None,
        };
        let sql = RumSql::new(application, &range, 100);
        let reads: [(&str, String); 5] = [
            ("sessions", sql.sessions()),
            ("timeline", sql.timeline(Uuid::now_v7())),
            ("errors", sql.error_groups()),
            ("error", sql.error(Uuid::now_v7())),
            ("performance", sql.performance()),
        ];
        for (read, statement) in &reads {
            assert!(
                statement.contains(&format!("application_id = '{application}'")),
                "{read}"
            );
            assert!(
                statement.contains("ingested_at >= '2026-11-25T00:00:00.000000Z'")
                    && statement.contains("ingested_at < '2026-11-26T00:00:00.000000Z'"),
                "{read} prunes by ingestion range"
            );
            assert!(statement.contains(EVENTS), "{read}");
            assert!(
                statement.contains("LIMIT"),
                "{read} is bounded: {statement}"
            );
            assert!(
                !statement.contains("approx_"),
                "{read} percentiles are exact"
            );
        }
        for statement in [sql.sessions(), sql.error_groups(), sql.performance()] {
            assert!(
                statement.contains("GROUP BY"),
                "breakdowns aggregate in SQL"
            );
        }
        // The sampling-rate breakdown is capped, never grouped open-ended;
        // its full cardinality is a count.
        let performance = sql.performance();
        assert!(!performance.contains("GROUP BY sample_rate"));
        assert!(performance.contains(&format!("ORDER BY sample_rate LIMIT {MAX_SAMPLE_RATES}")));
        assert!(performance.contains("count(DISTINCT sample_rate)"));
    }
}
