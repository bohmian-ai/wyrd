//! The Bifrost statements behind every RUM read.
//!
//! Each read issues a fixed, small number of statements, which the return
//! types fix: one per sessions list, timeline, error list, and error detail,
//! and three concurrent ones per performance read. Every statement selects
//! one application's rows of `bifrost.rum.events` inside an ingestion-time
//! range, so Bifrost prunes hourly partitions and Bloom-filters the
//! application, and every breakdown aggregates in SQL with exact percentiles.

use chrono::SecondsFormat;
use uuid::Uuid;
use wyrd_spec::rum::RumRange;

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

    /// The three concurrent performance statements: the exact p75 of each
    /// vital over each view's latest sample; views per sampling rate with
    /// the views whose browser can measure each vital; and resources by p75.
    pub(super) fn performance(&self) -> [String; 3] {
        let scope = &self.scope;
        let limit = self.limit;
        [
            format!(
                "SELECT name, count(*) AS views, \
                        percentile_cont(0.75) WITHIN GROUP (ORDER BY value) AS p75 FROM ( \
                    SELECT name, value, row_number() OVER ( \
                        PARTITION BY view_id, name ORDER BY client_time DESC, sequence DESC \
                    ) AS newest FROM {EVENTS} WHERE {scope} AND kind = 'vital') \
                 WHERE newest = 1 GROUP BY name"
            ),
            format!(
                "SELECT sample_rate, count(*) AS views, \
                        sum(CASE WHEN vital_support LIKE '%LCP%' THEN 1 ELSE 0 END) AS lcp, \
                        sum(CASE WHEN vital_support LIKE '%INP%' THEN 1 ELSE 0 END) AS inp, \
                        sum(CASE WHEN vital_support LIKE '%CLS%' THEN 1 ELSE 0 END) AS cls \
                 FROM {EVENTS} WHERE {scope} AND kind = 'view' GROUP BY sample_rate"
            ),
            format!(
                "SELECT name, method, count(*) AS requests, \
                        sum(CASE WHEN outcome <> 'ok' OR status_code >= 500 THEN 1 ELSE 0 END) \
                            AS failures, \
                        percentile_cont(0.75) WITHIN GROUP (ORDER BY duration_ms) AS p75_ms \
                 FROM {EVENTS} WHERE {scope} AND kind = 'resource' \
                 GROUP BY name, method ORDER BY p75_ms DESC LIMIT {limit}"
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};

    use super::*;

    /// Proves every RUM read issues its fixed statement count, each one
    /// pruned by application and ingestion range, bounded, and aggregated in
    /// SQL rather than fetched for aggregation elsewhere.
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
        let reads: [(&str, Vec<String>); 5] = [
            ("sessions", vec![sql.sessions()]),
            ("timeline", vec![sql.timeline(Uuid::now_v7())]),
            ("errors", vec![sql.error_groups()]),
            ("error", vec![sql.error(Uuid::now_v7())]),
            ("performance", sql.performance().to_vec()),
        ];
        let counts: Vec<(&str, usize)> =
            reads.iter().map(|(read, sql)| (*read, sql.len())).collect();
        assert_eq!(
            counts,
            [
                ("sessions", 1),
                ("timeline", 1),
                ("errors", 1),
                ("error", 1),
                ("performance", 3)
            ]
        );
        for (read, statements) in &reads {
            for statement in statements {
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
                    statement.contains("LIMIT") || statement.contains("GROUP BY"),
                    "{read} is bounded or aggregated: {statement}"
                );
                assert!(
                    !statement.contains("approx_"),
                    "{read} percentiles are exact"
                );
            }
        }
        for statement in [sql.sessions(), sql.error_groups()]
            .into_iter()
            .chain(sql.performance())
        {
            assert!(
                statement.contains("GROUP BY"),
                "breakdowns aggregate in SQL"
            );
        }
    }
}
