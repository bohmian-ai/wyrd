//! The Bifrost statements behind every RUM read, and their page cursors.
//!
//! Every statement selects one application's rows of `bifrost.rum.events`
//! inside an ingestion-time range, bound as `$1` from, `$2` to and `$3`
//! application id, so Bifrost prunes hourly partitions and Bloom-filters the
//! application; every other value is bound too. Lists read one row past
//! [`RUM_PAGE_ROWS`] to know whether a page follows, and continue strictly
//! after the last shown row through an opaque [`Cursor`] bound to the
//! application, range and selection it was issued for.

use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wyrd_spec::rum::{RUM_PAGE_ROWS, RUM_PREVIEW_ROWS, RumContractError, RumRange, RumVitalName};
use wyrd_spec::vala::api::QueryParam;

/// Fully qualified name of the event table.
pub(super) const EVENTS: &str = "bifrost.rum.events";

/// Rows a page statement reads: one past the shown page.
const READ_ROWS: usize = RUM_PAGE_ROWS + 1;

/// Longest cursor accepted; a group cursor carries its type and message.
const CURSOR_MAX_BYTES: usize = 8 * 1024;

/// The range and application predicate every statement starts with.
const SCOPE: &str = "wyrd_ingested_at >= $1::timestamptz AND wyrd_ingested_at < $2::timestamptz \
                     AND application_id = $3";

/// One statement and its bound parameters.
pub(super) struct Statement {
    /// The SQL text.
    pub(super) sql: String,
    /// Its positional parameters, `$1` first.
    pub(super) params: Vec<QueryParam>,
}

/// A bound instant, as the query plane casts `$n::timestamptz`.
fn instant(at: DateTime<Utc>) -> QueryParam {
    QueryParam::String(at.to_rfc3339_opts(SecondsFormat::Micros, true))
}

/// The instant of `micros` since the epoch.
fn from_micros(micros: i64) -> Result<DateTime<Utc>, RumContractError> {
    DateTime::from_timestamp_micros(micros).ok_or_else(foreign)
}

/// The refusal of a cursor that does not continue this read.
fn foreign() -> RumContractError {
    RumContractError::new("cursor", "is not a continuation of this read")
}

/// Where a page ends, and the selection it pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "k", deny_unknown_fields)]
enum Mark {
    /// The last shown session of a list filtered by `page`.
    Sessions {
        /// Page-name membership the list was filtered by.
        page: Option<String>,
        /// Its `last_seen`, in microseconds.
        at: i64,
        /// Its id.
        id: Uuid,
    },
    /// The last shown event of `session`'s timeline.
    Timeline {
        /// The session.
        session: Uuid,
        /// Its sequence.
        sequence: i64,
        /// Its client time, in microseconds.
        at: i64,
        /// Its id.
        id: Uuid,
    },
    /// The last shown error group.
    Groups {
        /// Its occurrences.
        count: i64,
        /// Its `last_seen`, in microseconds.
        at: i64,
        /// Its type.
        error_type: String,
        /// Its message.
        message: String,
    },
    /// The last shown occurrence of one group.
    Occurrences {
        /// The group's type.
        error_type: String,
        /// The group's message.
        message: String,
        /// Its receipt time, in microseconds.
        at: i64,
        /// Its id.
        id: Uuid,
    },
}

/// An opaque continuation: the application and range it was issued for,
/// and where its page ended. It grants nothing; the read is authorized anew.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    /// Application id.
    a: Uuid,
    /// Range start, in microseconds.
    f: i64,
    /// Range end, in microseconds.
    t: i64,
    /// The selection and position.
    m: Mark,
}

/// The statements of one application's reads over one range.
pub(super) struct RumSql {
    /// The application.
    application_id: Uuid,
    /// The validated range.
    range: RumRange,
}

impl RumSql {
    /// Statements over `application_id`'s events in `range`.
    pub(super) const fn new(application_id: Uuid, range: RumRange) -> Self {
        Self {
            application_id,
            range,
        }
    }

    /// `$1`, `$2` and `$3`, followed by `rest`.
    fn bind(&self, rest: impl IntoIterator<Item = QueryParam>) -> Vec<QueryParam> {
        [
            instant(self.range.from),
            instant(self.range.to),
            QueryParam::String(self.application_id.to_string()),
        ]
        .into_iter()
        .chain(rest)
        .collect()
    }

    /// The range every statement reads.
    pub(super) const fn range(&self) -> &RumRange {
        &self.range
    }

    /// The opaque cursor continuing after `mark`.
    fn cursor(&self, mark: Mark) -> String {
        let cursor = Cursor {
            a: self.application_id,
            f: self.range.from.timestamp_micros(),
            t: self.range.to.timestamp_micros(),
            m: mark,
        };
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&cursor).unwrap_or_default())
    }

    /// The position `raw` continues after, when it was issued for this
    /// application and range.
    ///
    /// # Errors
    /// Returns [`RumContractError`] naming `cursor` for a malformed cursor
    /// or one issued for another application or range.
    fn mark(&self, raw: &str) -> Result<Mark, RumContractError> {
        (!raw.is_empty() && raw.len() <= CURSOR_MAX_BYTES)
            .then(|| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(raw)
                    .ok()
            })
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
            .filter(|cursor| {
                cursor.a == self.application_id
                    && cursor.f == self.range.from.timestamp_micros()
                    && cursor.t == self.range.to.timestamp_micros()
            })
            .map(|cursor| cursor.m)
            .ok_or_else(foreign)
    }

    /// One page of sessions, latest `last_seen` first, optionally only those
    /// that viewed `page`, after `cursor`. Membership filters session groups,
    /// so a matching session keeps all its events.
    ///
    /// # Errors
    /// Returns [`RumContractError`] for a cursor of another read.
    pub(super) fn sessions(
        &self,
        page: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<Statement, RumContractError> {
        let after = cursor
            .map(|raw| match self.mark(raw)? {
                Mark::Sessions {
                    page: marked,
                    at,
                    id,
                } if marked.as_deref() == page => Ok((from_micros(at)?, id)),
                _ => Err(foreign()),
            })
            .transpose()?;
        let mut params = Vec::new();
        let mut having = Vec::new();
        if let Some(page) = page {
            params.push(QueryParam::String(page.to_owned()));
            having.push(format!(
                "count(*) FILTER (WHERE kind = 'view' AND name = ${}) > 0",
                params.len() + 3
            ));
        }
        if let Some((at, id)) = after {
            params.extend([instant(at), QueryParam::String(id.to_string())]);
            let (at, id) = (params.len() + 2, params.len() + 3);
            having.push(format!(
                "(max(client_time) < ${at}::timestamptz \
                  OR (max(client_time) = ${at}::timestamptz AND session_id > ${id}))"
            ));
        }
        let having = if having.is_empty() {
            String::new()
        } else {
            format!(" HAVING {}", having.join(" AND "))
        };
        Ok(Statement {
            sql: format!(
                "SELECT session_id, min(client_time) AS first_seen, \
                        max(client_time) AS last_seen, \
                        last_value(release ORDER BY client_time, sequence) AS release, \
                        last_value(environment ORDER BY client_time, sequence) AS environment, \
                        count(*) FILTER (WHERE kind = 'view') AS views, \
                        count(*) FILTER (WHERE kind = 'error') AS errors, \
                        count(*) AS events, min(sample_rate) AS sample_rate \
                 FROM {EVENTS} WHERE {SCOPE} GROUP BY session_id{having} \
                 ORDER BY last_seen DESC, session_id ASC LIMIT {READ_ROWS}"
            ),
            params: self.bind(params),
        })
    }

    /// The cursor after session `id` last seen `at` in a list filtered by `page`.
    pub(super) fn after_session(&self, page: Option<&str>, at: DateTime<Utc>, id: Uuid) -> String {
        self.cursor(Mark::Sessions {
            page: page.map(str::to_owned),
            at: at.timestamp_micros(),
            id,
        })
    }

    /// One page of `session_id`'s events in sequence order, after `cursor`.
    ///
    /// # Errors
    /// Returns [`RumContractError`] for a cursor of another read.
    pub(super) fn timeline(
        &self,
        session_id: Uuid,
        cursor: Option<&str>,
    ) -> Result<Statement, RumContractError> {
        let after = cursor
            .map(|raw| match self.mark(raw)? {
                Mark::Timeline {
                    session,
                    sequence,
                    at,
                    id,
                } if session == session_id => Ok((sequence, from_micros(at)?, id)),
                _ => Err(foreign()),
            })
            .transpose()?;
        let mut params = vec![QueryParam::String(session_id.to_string())];
        let continuation = match after {
            None => "",
            Some((sequence, at, id)) => {
                params.extend([
                    QueryParam::Int(sequence),
                    instant(at),
                    QueryParam::String(id.to_string()),
                ]);
                " AND (sequence > $5 OR (sequence = $5 AND client_time > $6::timestamptz) \
                   OR (sequence = $5 AND client_time = $6::timestamptz AND event_id > $7))"
            }
        };
        Ok(Statement {
            sql: format!(
                "SELECT event, release, environment, sample_rate, wyrd_ingested_at AS ingested_at, \
                        sequence, client_time, event_id \
                 FROM {EVENTS} WHERE {SCOPE} AND session_id = $4{continuation} \
                 ORDER BY sequence ASC, client_time ASC, event_id ASC LIMIT {READ_ROWS}"
            ),
            params: self.bind(params),
        })
    }

    /// The cursor after event `id` of `session` at `sequence` and client time `at`.
    pub(super) fn after_event(
        &self,
        session: Uuid,
        sequence: i64,
        at: DateTime<Utc>,
        id: Uuid,
    ) -> String {
        self.cursor(Mark::Timeline {
            session,
            sequence,
            at: at.timestamp_micros(),
            id,
        })
    }

    /// One page of error groups by exact type and message, most occurrences
    /// first, after `cursor`.
    ///
    /// # Errors
    /// Returns [`RumContractError`] for a cursor of another read.
    pub(super) fn error_groups(&self, cursor: Option<&str>) -> Result<Statement, RumContractError> {
        let mut params = Vec::new();
        let continuation = match cursor.map(|raw| self.mark(raw)).transpose()? {
            None => "",
            Some(Mark::Groups {
                count,
                at,
                error_type,
                message,
            }) => {
                params.extend([
                    QueryParam::Int(count),
                    instant(from_micros(at)?),
                    QueryParam::String(error_type),
                    QueryParam::String(message),
                ]);
                " HAVING count(*) < $4 \
                   OR (count(*) = $4 AND max(wyrd_ingested_at) < $5::timestamptz) \
                   OR (count(*) = $4 AND max(wyrd_ingested_at) = $5::timestamptz AND error_type > $6) \
                   OR (count(*) = $4 AND max(wyrd_ingested_at) = $5::timestamptz \
                       AND error_type = $6 AND message > $7)"
            }
            Some(_) => return Err(foreign()),
        };
        Ok(Statement {
            sql: format!(
                "SELECT error_type, message, count(*) AS occurrences, \
                        approx_distinct(session_id) AS sessions_estimate, \
                        max(wyrd_ingested_at) AS last_seen \
                 FROM {EVENTS} WHERE {SCOPE} AND kind = 'error' \
                 GROUP BY error_type, message{continuation} \
                 ORDER BY occurrences DESC, last_seen DESC, error_type ASC, message ASC \
                 LIMIT {READ_ROWS}"
            ),
            params: self.bind(params),
        })
    }

    /// The cursor after the group of `error_type` and `message`.
    pub(super) fn after_group(
        &self,
        count: u64,
        at: DateTime<Utc>,
        error_type: &str,
        message: &str,
    ) -> String {
        self.cursor(Mark::Groups {
            count: i64::try_from(count).unwrap_or(i64::MAX),
            at: at.timestamp_micros(),
            error_type: error_type.to_owned(),
            message: message.to_owned(),
        })
    }

    /// One page of the exact group's occurrences, latest receipt first,
    /// after `cursor`.
    ///
    /// # Errors
    /// Returns [`RumContractError`] for a cursor of another read.
    pub(super) fn occurrences(
        &self,
        error_type: &str,
        message: &str,
        cursor: Option<&str>,
    ) -> Result<Statement, RumContractError> {
        let after = cursor
            .map(|raw| match self.mark(raw)? {
                Mark::Occurrences {
                    error_type: marked_type,
                    message: marked_message,
                    at,
                    id,
                } if marked_type == error_type && marked_message == message => {
                    Ok((from_micros(at)?, id))
                }
                _ => Err(foreign()),
            })
            .transpose()?;
        let mut params = vec![
            QueryParam::String(error_type.to_owned()),
            QueryParam::String(message.to_owned()),
        ];
        let continuation = match after {
            None => "",
            Some((at, id)) => {
                params.extend([instant(at), QueryParam::String(id.to_string())]);
                " AND (wyrd_ingested_at < $6::timestamptz \
                   OR (wyrd_ingested_at = $6::timestamptz AND event_id > $7))"
            }
        };
        Ok(Statement {
            sql: format!(
                "SELECT event_id, wyrd_ingested_at AS ingested_at, client_time, session_id, view_id, \
                        release, environment \
                 FROM {EVENTS} WHERE {SCOPE} AND kind = 'error' \
                   AND error_type = $4 AND message = $5{continuation} \
                 ORDER BY wyrd_ingested_at DESC, event_id ASC LIMIT {READ_ROWS}"
            ),
            params: self.bind(params),
        })
    }

    /// The cursor after occurrence `id` received `at` of the given group.
    pub(super) fn after_occurrence(
        &self,
        error_type: &str,
        message: &str,
        at: DateTime<Utc>,
        id: Uuid,
    ) -> String {
        self.cursor(Mark::Occurrences {
            error_type: error_type.to_owned(),
            message: message.to_owned(),
            at: at.timestamp_micros(),
            id,
        })
    }

    /// The one error event `event_id`.
    pub(super) fn error(&self, event_id: Uuid) -> Statement {
        Statement {
            sql: format!(
                "SELECT event, release, environment, sample_rate, wyrd_ingested_at AS ingested_at \
                 FROM {EVENTS} WHERE {SCOPE} AND kind = 'error' AND event_id = $4 LIMIT 1"
            ),
            params: self.bind([QueryParam::String(event_id.to_string())]),
        }
    }

    /// Each vital's measured views and approximate p75 over every view's
    /// latest sample in range.
    pub(super) fn vitals(&self) -> Statement {
        Statement {
            sql: format!(
                "WITH latest_vitals AS ( \
                   SELECT view_id, name, last_value(value ORDER BY client_time, sequence) AS value \
                   FROM {EVENTS} WHERE {SCOPE} AND kind = 'vital' GROUP BY view_id, name) \
                 SELECT name, count(*) AS measured_views, \
                        approx_percentile_cont(value, 0.75) AS p75 \
                 FROM latest_vitals GROUP BY name ORDER BY name"
            ),
            params: self.bind([]),
        }
    }

    /// `vital`'s trend: per `interval` bucket from the range start, each
    /// view's latest sample received in it.
    pub(super) fn trend(&self, vital: RumVitalName, interval: &str) -> Statement {
        Statement {
            sql: format!(
                "WITH bucket_vitals AS ( \
                   SELECT date_bin($4::interval, wyrd_ingested_at, $1::timestamptz) AS at, view_id, \
                          last_value(value ORDER BY client_time, sequence) AS value \
                   FROM {EVENTS} WHERE {SCOPE} AND kind = 'vital' AND name = $5 \
                   GROUP BY at, view_id) \
                 SELECT at, count(*) AS measured_views, \
                        approx_percentile_cont(value, 0.75) AS p75 \
                 FROM bucket_vitals GROUP BY at ORDER BY at"
            ),
            params: self.bind([
                QueryParam::String(interval.to_owned()),
                QueryParam::String(vital.as_str().to_owned()),
            ]),
        }
    }

    /// The pages with the highest LCP p75: views declared in range, each
    /// with its latest vitals received in range.
    pub(super) fn pages(&self) -> Statement {
        let latest = |vital: &str| {
            format!(
                "last_value(value ORDER BY client_time, sequence) FILTER (WHERE name = '{vital}')"
            )
        };
        let (lcp, inp, cls) = (latest("LCP"), latest("INP"), latest("CLS"));
        Statement {
            sql: format!(
                "WITH page_views AS ( \
                   SELECT view_id, last_value(name ORDER BY client_time, sequence) AS page \
                   FROM {EVENTS} WHERE {SCOPE} AND kind = 'view' GROUP BY view_id \
                 ), view_vitals AS ( \
                   SELECT view_id, {lcp} AS lcp, {inp} AS inp, {cls} AS cls \
                   FROM {EVENTS} WHERE {SCOPE} AND kind = 'vital' GROUP BY view_id) \
                 SELECT p.page, count(*) AS views, count(v.lcp) AS lcp_views, \
                        count(v.inp) AS inp_views, count(v.cls) AS cls_views, \
                        approx_percentile_cont(v.lcp, 0.75) AS lcp_p75_ms, \
                        approx_percentile_cont(v.inp, 0.75) AS inp_p75_ms, \
                        approx_percentile_cont(v.cls, 0.75) AS cls_p75 \
                 FROM page_views p LEFT JOIN view_vitals v ON v.view_id = p.view_id \
                 GROUP BY p.page \
                 ORDER BY lcp_p75_ms DESC NULLS LAST, views DESC, p.page ASC \
                 LIMIT {RUM_PREVIEW_ROWS}"
            ),
            params: self.bind([]),
        }
    }

    /// The requests with the highest p75 duration, with their failures: no
    /// response, or a status of 500 or more.
    pub(super) fn resources(&self) -> Statement {
        let failed = "count(*) FILTER (WHERE outcome <> 'ok' OR status_code >= 500)";
        Statement {
            sql: format!(
                "SELECT method, name AS url, count(*) AS requests, {failed} AS failures, \
                        100.0 * {failed} / count(*) AS failure_percent, \
                        approx_percentile_cont(duration_ms, 0.75) AS p75_ms \
                 FROM {EVENTS} WHERE {SCOPE} AND kind = 'resource' \
                 GROUP BY method, name \
                 ORDER BY p75_ms DESC NULLS LAST, requests DESC, method ASC, url ASC \
                 LIMIT {RUM_PREVIEW_ROWS}"
            ),
            params: self.bind([]),
        }
    }

    /// The lowest and highest session sampling rate over every event kind.
    pub(super) fn sampling(&self) -> Statement {
        Statement {
            sql: format!(
                "SELECT min(sample_rate) AS min_sample_rate, max(sample_rate) AS max_sample_rate \
                 FROM {EVENTS} WHERE {SCOPE}"
            ),
            params: self.bind([]),
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;

    fn sql(application_id: Uuid, hour: u32) -> RumSql {
        let at = |hour| {
            Utc.with_ymd_and_hms(2026, 11, 25, hour, 0, 0)
                .single()
                .expect("valid")
        };
        RumSql::new(
            application_id,
            RumRange {
                from: at(hour),
                to: at(hour + 1),
            },
        )
    }

    /// Proves a cursor continues only the read it was issued for: the same
    /// application, range and selection, never another list, session,
    /// group, or page filter, and never a tampered or oversized string.
    ///
    /// # Panics
    /// Panics when a foreign cursor is accepted or an own cursor refused.
    #[test]
    fn cursors_continue_only_their_own_read() {
        let application = Uuid::now_v7();
        let own = sql(application, 1);
        let (session, id) = (Uuid::now_v7(), Uuid::now_v7());
        let at = Utc::now();
        let sessions = own.after_session(Some("/cart"), at, id);
        let timeline = own.after_event(session, 3, at, id);
        let group = own.after_group(2, at, "TypeError", "x");
        let occurrence = own.after_occurrence("TypeError", "x", at, id);

        assert!(own.sessions(Some("/cart"), Some(&sessions)).is_ok());
        assert!(own.timeline(session, Some(&timeline)).is_ok());
        assert!(own.error_groups(Some(&group)).is_ok());
        assert!(own.occurrences("TypeError", "x", Some(&occurrence)).is_ok());

        let refused = [
            own.sessions(None, Some(&sessions)).err(),
            own.sessions(Some("/home"), Some(&sessions)).err(),
            own.sessions(Some("/cart"), Some(&group)).err(),
            own.timeline(Uuid::now_v7(), Some(&timeline)).err(),
            own.error_groups(Some(&occurrence)).err(),
            own.occurrences("TypeError", "y", Some(&occurrence)).err(),
            sql(Uuid::now_v7(), 1)
                .timeline(session, Some(&timeline))
                .err(),
            sql(application, 2).error_groups(Some(&group)).err(),
            own.error_groups(Some("not-a-cursor")).err(),
            own.error_groups(Some(&"A".repeat(CURSOR_MAX_BYTES + 1)))
                .err(),
        ];
        for (case, refusal) in refused.into_iter().enumerate() {
            assert_eq!(
                refusal.map(|error| error.field),
                Some("cursor".to_owned()),
                "case {case}"
            );
        }
    }
}
