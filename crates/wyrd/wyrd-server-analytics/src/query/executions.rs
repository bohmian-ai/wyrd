//! Shared analytical population definitions across `Observe`, `Home`, and
//! `Verify`: the named-operation span predicate and the canonical selected
//! execution / checkpoint relation.
//!
//! Consolidating these SQL definitions here guarantees that Verify search,
//! Verify summaries, Verify facets, Drift history, Home starter verification
//! outcomes, Overview, and Home Services evaluate the exact same population
//! and winning-checkpoint semantics without duplicating fragments across crates.

/// Shared named-operation span predicate for Overview, Home Services, Home
/// trends, and Home starter operations.
///
/// Matches spans carrying a non-empty `service_name` that are server (`2`),
/// consumer (`5`), or root (`parent_span_id IS NULL`) operations.
pub const NAMED_OPERATIONS_PREDICATE: &str = "service_name IS NOT NULL AND service_name <> '' AND (kind IN (2, 5) OR parent_span_id IS NULL)";

/// Input table of a store that publishes no lifecycles.
const VERIFY_EXECUTION_INPUTS: &str = "bifrost.verification.execution_inputs";

/// Lifecycle and checkpoint event table of a store that publishes no
/// lifecycles.
const VERIFY_EXECUTION_EVENTS: &str = "bifrost.verification.execution_events";

/// Output table of a store that publishes no lifecycles.
const VERIFY_EXECUTION_OUTPUTS: &str = "bifrost.verification.execution_outputs";

/// Result table of a store that publishes no lifecycles.
const VERIFY_RESULTS: &str = "bifrost.verification.results";

/// Published lifecycles: one row for each execution whose input was
/// activated, whether or not it has ended.
pub const VERIFY_EXECUTIONS: &str = "bifrost.verification.executions";

/// Published history: one row for each input, progress record and output, told
/// apart by `kind`.
pub const VERIFY_EXECUTION_HISTORY: &str = "bifrost.verification.execution_history";

/// Registered Bifrost GitHub pull-request review association table.
pub const VERIFY_PR_REVIEWS: &str = "bifrost.github.pull_request_reviews";

/// The relation holding the input of each execution, from the store's published
/// history when it has `lifecycles`.
#[must_use]
pub fn execution_inputs(lifecycles: bool) -> String {
    if lifecycles {
        format!("(SELECT * FROM {VERIFY_EXECUTION_HISTORY} WHERE kind = 'input')")
    } else {
        VERIFY_EXECUTION_INPUTS.to_owned()
    }
}

/// The relation holding the output of each result, from the store's published
/// history when it has `lifecycles`, which holds a winner's alone.
#[must_use]
pub fn execution_outputs(lifecycles: bool) -> String {
    if lifecycles {
        format!("(SELECT * FROM {VERIFY_EXECUTION_HISTORY} WHERE kind = 'output')")
    } else {
        VERIFY_EXECUTION_OUTPUTS.to_owned()
    }
}

/// The relation holding each result, from the store's published `lifecycles`
/// when it has them. An execution that ended without a result is not in it.
#[must_use]
pub fn execution_results(lifecycles: bool) -> String {
    if lifecycles {
        format!("(SELECT * FROM {VERIFY_EXECUTIONS} WHERE result_id IS NOT NULL)")
    } else {
        VERIFY_RESULTS.to_owned()
    }
}

/// Driving scope for the canonical selected-execution relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionSelectionMode<'a> {
    /// Verify search, summary, and facet queries scoped by input `recorded_at`
    /// in `[from_param, to_param)` with sanctioned lower bounds on event
    /// occurrence and result completion (and no upper completion bound so a
    /// result completed after the input window stays attached).
    RecordedRange {
        /// Positional placeholder for the inclusive start instant (e.g. `"$1"`).
        from_param: &'a str,
        /// Positional placeholder for the exclusive end instant (e.g. `"$2"`).
        to_param: &'a str,
    },
    /// Home starter verification outcomes scoped by result `ended_at` in
    /// `[from_param, to_param)`. Retains executions recorded before the window
    /// that completed inside it, while excluding losing queued results.
    CompletedRange {
        /// Positional placeholder for the inclusive start instant (e.g. `"$1"`).
        from_param: &'a str,
        /// Positional placeholder for the exclusive end instant (e.g. `"$2"`).
        to_param: &'a str,
    },
    /// Exact executions by identity (e.g. Drift current execution, or one
    /// page of a review's members).
    ExactExecutions {
        /// Comma-separated placeholders of the exact execution IDs (e.g.
        /// `"$1"` or `"$1, $2"`).
        execution_id_params: &'a str,
    },
    /// Binding-scoped history selection (e.g. Drift predecessor executions).
    BindingHistory {
        /// Positional placeholder for the exact binding ID (e.g. `"$1"`).
        binding_id_param: &'a str,
    },
}

/// Builder for the canonical `checkpoint` + `executions` (or `selected_results`)
/// CTEs shared across Verification and Home analytics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionSelection<'a> {
    /// Driving scope controlling input, event, and result predicates.
    mode: ExecutionSelectionMode<'a>,
    /// Whether to project optional pull-request review columns via a left join.
    include_reviews: bool,
    /// Whether the store publishes each execution's lifecycle, which the
    /// relation is then read from.
    lifecycles: bool,
}

/// The pull-request review columns [`ExecutionSelection::with_reviews`] adds.
const REVIEW_COLUMNS: &str = ", p.repository_policy_ref['name'] || '#' || CAST(p.pr_number AS VARCHAR) AS pull_request, \
     p.generation AS review_set, p.head_sha AS head, \
     p.repository_policy_ref['name'] || '@' || p.repository_policy_ref['version'] AS policy, \
     p.pr_number, p.host AS review_host, p.repository_id AS review_repository_id";

impl<'a> ExecutionSelection<'a> {
    /// Select executions whose inputs were recorded in `[from_param, to_param)`.
    #[must_use]
    pub const fn recorded_range(from_param: &'a str, to_param: &'a str) -> Self {
        Self {
            mode: ExecutionSelectionMode::RecordedRange {
                from_param,
                to_param,
            },
            include_reviews: false,
            lifecycles: false,
        }
    }

    /// Select completed winning results whose `ended_at` lies in `[from_param, to_param)`.
    #[must_use]
    pub const fn completed_range(from_param: &'a str, to_param: &'a str) -> Self {
        Self {
            mode: ExecutionSelectionMode::CompletedRange {
                from_param,
                to_param,
            },
            include_reviews: false,
            lifecycles: false,
        }
    }

    /// Select exact executions by their comma-separated identifier
    /// placeholders.
    #[must_use]
    pub const fn exact_executions(execution_id_params: &'a str) -> Self {
        Self {
            mode: ExecutionSelectionMode::ExactExecutions {
                execution_id_params,
            },
            include_reviews: false,
            lifecycles: false,
        }
    }

    /// Select all executions belonging to one binding identifier placeholder.
    #[must_use]
    pub const fn binding_history(binding_id_param: &'a str) -> Self {
        Self {
            mode: ExecutionSelectionMode::BindingHistory { binding_id_param },
            include_reviews: false,
            lifecycles: false,
        }
    }

    /// Include the optional `bifrost.github.pull_request_reviews` join columns
    /// (`pull_request`, `review_set`, `head`, `policy`, `pr_number`,
    /// `review_host`, `review_repository_id`).
    #[must_use]
    pub const fn with_reviews(mut self, include_reviews: bool) -> Self {
        self.include_reviews = include_reviews;
        self
    }

    /// Read the relation from the store's published lifecycles when it has
    /// them.
    ///
    /// `executions` then takes one scan of [`VERIFY_EXECUTIONS`], whose
    /// `admission_at` is the relation's `recorded_at`, and so does
    /// `selected_results`, of those with a result alone.
    #[must_use]
    pub const fn over_lifecycles(mut self, lifecycles: bool) -> Self {
        self.lifecycles = lifecycles;
        self
    }

    /// Emit the `WITH ...` CTE clause defining the selected relation.
    ///
    /// - For [`ExecutionSelectionMode::CompletedRange`], defines
    ///   `range_results`, `checkpoint`, and `selected_results`.
    /// - For all other modes, defines `checkpoint` and `executions`.
    /// - [Over lifecycles](Self::over_lifecycles), defines only the last of
    ///   either.
    #[must_use]
    pub fn cte_sql(&self) -> String {
        if self.lifecycles {
            return self.lifecycle_cte();
        }
        match self.mode {
            ExecutionSelectionMode::CompletedRange {
                from_param,
                to_param,
            } => format!(
                "WITH range_results AS (\
                   SELECT execution_id, result_id, verdict, ended_at \
                   FROM {VERIFY_RESULTS} \
                   WHERE ended_at >= {from_param}::timestamptz \
                     AND ended_at < {to_param}::timestamptz\
                 ), \
                 checkpoint AS (\
                   SELECT execution_id, \
                     last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence, event_id) \
                       FILTER (WHERE event = 'checkpoint') AS result_id \
                   FROM {VERIFY_EXECUTION_EVENTS} \
                   WHERE event = 'checkpoint' \
                     AND execution_id IN (SELECT DISTINCT execution_id FROM range_results) \
                   GROUP BY execution_id\
                 ), \
                 selected_results AS (\
                   SELECT r.execution_id, r.result_id, r.verdict, r.ended_at \
                   FROM range_results r \
                   JOIN {VERIFY_EXECUTION_INPUTS} i \
                     ON i.execution_id = r.execution_id \
                   LEFT JOIN checkpoint c \
                     ON c.execution_id = r.execution_id \
                   WHERE i.origin = 'direct' OR r.result_id = c.result_id\
                 )"
            ),
            ExecutionSelectionMode::RecordedRange {
                from_param,
                to_param,
            } => self.build_executions_cte(
                &format!("occurred_at >= {from_param}::timestamptz"),
                &format!("r.ended_at >= {from_param}::timestamptz"),
                &format!(
                    "i.recorded_at >= {from_param}::timestamptz AND i.recorded_at < {to_param}::timestamptz"
                ),
            ),
            ExecutionSelectionMode::ExactExecutions {
                execution_id_params,
            } => self.build_executions_cte(
                &format!("execution_id IN ({execution_id_params})"),
                &format!("r.execution_id IN ({execution_id_params})"),
                &format!("i.execution_id IN ({execution_id_params})"),
            ),
            ExecutionSelectionMode::BindingHistory { binding_id_param } => self
                .build_executions_cte(
                    &format!(
                        "execution_id IN (SELECT execution_id FROM {VERIFY_EXECUTION_INPUTS} WHERE binding_id = {binding_id_param})"
                    ),
                    &format!(
                        "r.execution_id IN (SELECT execution_id FROM {VERIFY_EXECUTION_INPUTS} WHERE binding_id = {binding_id_param})"
                    ),
                    &format!("i.binding_id = {binding_id_param}"),
                ),
        }
    }

    /// Build the clause over the published lifecycles, with the same columns
    /// and rules as over the recorded tables.
    fn lifecycle_cte(&self) -> String {
        let scope = match self.mode {
            ExecutionSelectionMode::CompletedRange {
                from_param,
                to_param,
            } => {
                return format!(
                    "WITH selected_results AS (\
                       SELECT execution_id, result_id, verdict, ended_at \
                       FROM {VERIFY_EXECUTIONS} \
                       WHERE result_id IS NOT NULL \
                         AND ended_at >= {from_param}::timestamptz \
                         AND ended_at < {to_param}::timestamptz\
                     )"
                );
            }
            ExecutionSelectionMode::RecordedRange {
                from_param,
                to_param,
            } => format!(
                "i.admission_at >= {from_param}::timestamptz AND i.admission_at < {to_param}::timestamptz"
            ),
            ExecutionSelectionMode::ExactExecutions {
                execution_id_params,
            } => format!("i.execution_id IN ({execution_id_params})"),
            ExecutionSelectionMode::BindingHistory { binding_id_param } => {
                format!("i.binding_id = {binding_id_param}")
            }
        };
        let (review_cols, review_join) = self.reviews();
        format!(
            "WITH executions AS (\
               SELECT i.execution_id, i.admission_at AS recorded_at, i.verifier_card_uid, \
                 i.binding_id, i.group_id, i.origin, i.run_id, \
                 i.subject_kind, i.subject_name, i.subject_version, i.subject_card_uid, \
                 i.workload_card_uid, \
                 CASE WHEN i.subject_kind = 'Repository' THEN i.subject_name END AS repository, \
                 i.service_name, i.service_version, i.deployment_environment, \
                 i.result_id, i.verdict, i.started_at, i.ended_at, \
                 CASE WHEN i.result_id IS NOT NULL THEN i.window_start END AS window_start, \
                 CASE WHEN i.result_id IS NOT NULL THEN i.window_end END AS window_end, \
                 CASE WHEN i.started_at IS NOT NULL AND i.ended_at IS NOT NULL \
                   THEN CAST(EXTRACT(EPOCH FROM (i.ended_at - i.started_at)) * 1000.0 AS DOUBLE) \
                 END AS duration_ms, \
                 i.status AS status\
                 {review_cols} \
               FROM {VERIFY_EXECUTIONS} i\
               {review_join} \
               WHERE {scope}\
             )"
        )
    }

    /// The review columns and the join they come from, or nothing without
    /// [`Self::with_reviews`].
    fn reviews(&self) -> (&'static str, String) {
        if !self.include_reviews {
            return ("", String::new());
        }
        (
            REVIEW_COLUMNS,
            format!(
                " LEFT JOIN {VERIFY_PR_REVIEWS} p \
                    ON p.execution_id = i.execution_id \
                   AND p.verifier_card_uid = i.verifier_card_uid"
            ),
        )
    }

    /// Build the `WITH checkpoint AS (...), executions AS (...)` clause for
    /// input-driven selection modes.
    fn build_executions_cte(
        &self,
        event_scope: &str,
        result_scope: &str,
        input_scope: &str,
    ) -> String {
        let (review_cols, review_join) = self.reviews();
        format!(
            "WITH checkpoint AS (\
               SELECT execution_id, \
                 last_value(status ORDER BY occurred_at, event_id) \
                   FILTER (WHERE event = 'status') AS status, \
                 last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence, event_id) \
                   FILTER (WHERE event = 'checkpoint') AS result_id \
               FROM {VERIFY_EXECUTION_EVENTS} \
               WHERE event IN ('status', 'checkpoint') \
                 AND {event_scope} \
               GROUP BY execution_id\
             ), \
             executions AS (\
               SELECT i.execution_id, i.recorded_at, i.verifier_card_uid, i.binding_id, \
                 i.group_id, i.origin, i.run_id, \
                 i.subject_kind, i.subject_name, i.subject_version, i.subject_card_uid, \
                 i.workload_card_uid, \
                 CASE WHEN i.subject_kind = 'Repository' THEN i.subject_name END AS repository, \
                 i.service_name, i.service_version, i.deployment_environment, \
                 r.result_id, r.verdict, r.started_at, r.ended_at, r.window_start, r.window_end, \
                 CASE WHEN r.started_at IS NOT NULL AND r.ended_at IS NOT NULL \
                   THEN CAST(EXTRACT(EPOCH FROM (r.ended_at - r.started_at)) * 1000.0 AS DOUBLE) \
                 END AS duration_ms, \
                 CASE WHEN i.origin = 'direct' \
                   THEN CASE WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END \
                   ELSE coalesce(c.status, 'pending') \
                 END AS status\
                 {review_cols} \
               FROM {VERIFY_EXECUTION_INPUTS} i \
               LEFT JOIN checkpoint c ON c.execution_id = i.execution_id \
               LEFT JOIN {VERIFY_RESULTS} r \
                 ON r.execution_id = i.execution_id \
                AND {result_scope} \
                AND (i.origin = 'direct' OR r.result_id = c.result_id)\
               {review_join} \
               WHERE {input_scope}\
             )"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves completion-range selection references `bifrost.verification.results`
    /// once, omits `recorded_at` bounds, and preserves winning-checkpoint rules.
    ///
    /// # Panics
    /// Panics if the CTE duplicates the results scan or filters on `recorded_at`.
    #[test]
    fn completed_range_has_single_results_reference_and_no_recorded_at_bound() {
        let sql = ExecutionSelection::completed_range("$1", "$2").cte_sql();
        assert_eq!(sql.matches(VERIFY_RESULTS).count(), 1);
        assert!(!sql.contains("recorded_at"));
        assert!(sql.contains("i.origin = 'direct' OR r.result_id = c.result_id"));
    }

    /// Proves recorded-range selection omits the PR reviews join unless
    /// requested and preserves lower-only bounds on events and results.
    ///
    /// # Panics
    /// Panics if review joins leak into plain queries or upper completion bounds appear.
    #[test]
    fn recorded_range_omits_reviews_unless_requested() {
        let plain = ExecutionSelection::recorded_range("$1", "$2").cte_sql();
        assert!(!plain.contains(VERIFY_PR_REVIEWS));
        assert!(
            plain.contains("i.recorded_at >= $1::timestamptz AND i.recorded_at < $2::timestamptz")
        );
        assert!(plain.contains("occurred_at >= $1::timestamptz"));
        assert!(plain.contains("r.ended_at >= $1::timestamptz"));
        assert!(!plain.contains("r.ended_at < $2"));

        let reviewed = ExecutionSelection::recorded_range("$1", "$2")
            .with_reviews(true)
            .cte_sql();
        assert!(reviewed.contains(VERIFY_PR_REVIEWS));
        assert!(reviewed.contains("AS pull_request"));
    }

    /// The columns the `executions` relation of `sql` names after its scan's
    /// alias or an `AS`, in order.
    ///
    /// # Panics
    /// Panics when `sql` defines no such relation.
    fn columns(sql: &str) -> Vec<String> {
        let (_, relation) = sql.split_once("executions AS (SELECT ").expect("the CTE");
        let (listed, _) = relation.split_once(" FROM bifrost").expect("its scan");
        let mut depth = 0_i32;
        listed
            .split(|character| {
                depth += match character {
                    '(' => 1,
                    ')' => -1,
                    _ => 0,
                };
                depth == 0 && character == ','
            })
            .filter_map(|column| column.rsplit([' ', '.']).find(|name| !name.is_empty()))
            .map(str::to_owned)
            .collect()
    }

    /// Every selection takes one scan of the published lifecycles, bounded by
    /// admission alone, and offers the columns it offers over the recorded
    /// tables, so no statement over the relation knows which it reads.
    ///
    /// # Panics
    /// Panics when a selection reads another table, bounds completion, or
    /// loses, adds or moves a column.
    #[test]
    fn a_published_lifecycle_answers_every_selection_in_one_scan() {
        for (recorded, scope) in [
            (
                ExecutionSelection::recorded_range("$1", "$2"),
                "WHERE i.admission_at >= $1::timestamptz AND i.admission_at < $2::timestamptz)",
            ),
            (
                ExecutionSelection::recorded_range("$1", "$2").with_reviews(true),
                "WHERE i.admission_at >= $1::timestamptz AND i.admission_at < $2::timestamptz)",
            ),
            (
                ExecutionSelection::exact_executions("$1, $2"),
                "WHERE i.execution_id IN ($1, $2))",
            ),
            (
                ExecutionSelection::binding_history("$1"),
                "WHERE i.binding_id = $1)",
            ),
        ] {
            let sql = recorded.over_lifecycles(true).cte_sql();
            assert!(sql.ends_with(scope), "{sql}");
            assert_eq!(sql.matches("bifrost.verification.").count(), 1, "{sql}");
            assert_eq!(columns(&sql), columns(&recorded.cte_sql()), "{sql}");
        }
        let completed = ExecutionSelection::completed_range("$1", "$2")
            .over_lifecycles(true)
            .cte_sql();
        assert_eq!(completed.matches("bifrost.").count(), 1, "{completed}");
        assert!(completed.contains(VERIFY_EXECUTIONS), "{completed}");
        assert!(completed.contains("result_id IS NOT NULL"), "{completed}");
    }
}
