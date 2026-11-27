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

    /// The one performance statement, one scan of the range, its rows
    /// tagged by `section`.
    ///
    /// The scan groups once by a key that depends on `kind`: a vital by view
    /// and name, keeping the view's latest sample; a resource by name and
    /// method, with its exact p75; and a view by sampling rate. The outer
    /// levels read only that grouped result: `vital` rows carry the exact p75
    /// of each vital over the views' latest samples; `view` rows are the
    /// lowest [`MAX_SAMPLE_RATES`] rates, each carrying the range's total
    /// views, the views whose browser can measure each vital, and the
    /// distinct-rate count; `resource` rows are the slowest resources by p75,
    /// up to the row limit. No level reads the table twice, since a reused
    /// relation would be planned as another scan.
    pub(super) fn performance(&self) -> String {
        let scope = &self.scope;
        let limit = self.limit;
        let support = |vital: &str| {
            format!("sum(CASE WHEN vital_support LIKE '%{vital}%' THEN 1 ELSE 0 END)")
        };
        let (lcp, inp, cls) = (support("LCP"), support("INP"), support("CLS"));
        format!(
            "SELECT kind AS section, name, method, \
                    CASE WHEN kind = 'view' THEN views ELSE n END AS n, \
                    lcp, inp, cls, failures, rates, p75, sample_rate FROM ( \
               SELECT kind, name, method, sample_rate, n, failures, p75, \
                      sum(n) OVER (PARTITION BY kind) AS views, \
                      sum(lcp) OVER (PARTITION BY kind) AS lcp, \
                      sum(inp) OVER (PARTITION BY kind) AS inp, \
                      sum(cls) OVER (PARTITION BY kind) AS cls, \
                      count(*) OVER (PARTITION BY kind) AS rates, \
                      row_number() OVER (PARTITION BY kind ORDER BY \
                          CASE WHEN kind = 'resource' THEN -p75 ELSE sample_rate END \
                          ASC NULLS FIRST) AS place FROM ( \
                 SELECT kind, name, method, sample_rate, \
                        CASE WHEN kind = 'vital' THEN count(*) ELSE sum(n) END AS n, \
                        CASE WHEN kind = 'vital' \
                             THEN percentile_cont(0.75) WITHIN GROUP (ORDER BY latest) \
                             ELSE max(p75) END AS p75, \
                        sum(lcp) AS lcp, sum(inp) AS inp, sum(cls) AS cls, \
                        sum(failures) AS failures FROM ( \
                   SELECT kind, CASE WHEN kind = 'vital' THEN view_id END AS view_id, \
                          CASE WHEN kind = 'view' THEN NULL ELSE name END AS name, \
                          CASE WHEN kind = 'resource' THEN method END AS method, \
                          CASE WHEN kind = 'view' THEN sample_rate END AS sample_rate, \
                          count(*) AS n, \
                          last_value(value ORDER BY client_time, sequence) AS latest, \
                          {lcp} AS lcp, {inp} AS inp, {cls} AS cls, \
                          sum(CASE WHEN outcome <> 'ok' OR status_code >= 500 THEN 1 ELSE 0 END) \
                              AS failures, \
                          percentile_cont(0.75) WITHIN GROUP (ORDER BY duration_ms) AS p75 \
                   FROM {EVENTS} WHERE {scope} AND kind IN ('vital', 'view', 'resource') \
                   GROUP BY kind, CASE WHEN kind = 'vital' THEN view_id END, \
                            CASE WHEN kind = 'view' THEN NULL ELSE name END, \
                            CASE WHEN kind = 'resource' THEN method END, \
                            CASE WHEN kind = 'view' THEN sample_rate END) \
                 GROUP BY kind, name, method, sample_rate)) \
             WHERE kind = 'vital' OR (kind = 'resource' AND place <= {limit}) \
                OR (kind = 'view' AND place <= {MAX_SAMPLE_RATES})"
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
                statement.contains("LIMIT") || statement.contains("place <= "),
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
        assert!(performance.contains(&format!("place <= {MAX_SAMPLE_RATES}")));
    }

    /// Proves the performance statement scans the events range once: its
    /// plan over the table holds exactly one table scan, so no section
    /// reads the range again, and the statement plans and runs over an
    /// empty range.
    ///
    /// # Panics
    /// Panics when the statement does not plan or run, or plans other than
    /// one scan.
    #[tokio::test(flavor = "current_thread")]
    async fn performance_scans_the_range_once() {
        use std::sync::Arc;

        use arrow::datatypes::Schema;
        use datafusion::datasource::MemTable;
        use datafusion::physical_plan::displayable;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use vala_bifrost_redux::tables::{DomainTable as _, RumEventsTable};

        let context = SessionContext::new_with_config(
            SessionConfig::new().with_default_catalog_and_schema("bifrost", "rum"),
        );
        let schema = Arc::new(Schema::new(RumEventsTable::arrow_fields()));
        let table = MemTable::try_new(schema, vec![Vec::new()]).expect("an empty table");
        context
            .register_table("events", Arc::new(table))
            .expect("the table registers");
        let range = RumRange {
            from: Utc::now() - chrono::TimeDelta::hours(1),
            to: Utc::now(),
            limit: None,
        };
        let frame = context
            .sql(&RumSql::new(Uuid::now_v7(), &range, 100).performance())
            .await
            .expect("the statement plans");
        let plan = frame
            .clone()
            .create_physical_plan()
            .await
            .expect("the statement plans physically");
        let text = displayable(plan.as_ref()).indent(true).to_string();
        assert_eq!(
            text.matches("DataSourceExec").count(),
            1,
            "one scan: {text}"
        );
        assert!(
            frame
                .collect()
                .await
                .expect("the statement runs")
                .iter()
                .all(|batch| batch.num_rows() == 0)
        );
    }
}
