//! Shared analytical population definitions across `Observe`, `Home`, and
//! `Verify`: the named-operation span predicate and the canonical selected
//! execution relation.
//!
//! Consolidating these SQL definitions here guarantees that Verify search,
//! Verify summaries, Verify facets, Drift history, Home starter verification
//! outcomes, Overview, and Home Services evaluate the exact same population
//! and selected-result semantics without duplicating fragments across crates.

/// Shared named-operation span predicate for Overview, Home Services, Home
/// trends, and Home starter operations.
///
/// Matches spans carrying a non-empty `service_name` that are server (`2`),
/// consumer (`5`), or root (`parent_span_id IS NULL`) operations.
pub const NAMED_OPERATIONS_PREDICATE: &str = "service_name IS NOT NULL AND service_name <> '' AND (kind IN (2, 5) OR parent_span_id IS NULL)";

/// Published lifecycles: one row for each execution whose input was
/// activated, whether or not it has ended.
pub const VERIFY_EXECUTIONS: &str = "bifrost.verification.executions";

/// Registered Bifrost GitHub pull-request review association table.
pub const VERIFY_PR_REVIEWS: &str = "bifrost.github.pull_request_reviews";

/// The relation holding the input of each execution.
pub const EXECUTION_INPUTS: &str =
    "(SELECT * FROM bifrost.verification.execution_history WHERE kind = 'input')";

/// The relation holding the output of each selected result.
pub const EXECUTION_OUTPUTS: &str =
    "(SELECT * FROM bifrost.verification.execution_history WHERE kind = 'output')";

/// The relation holding each result. An execution that ended without one is
/// not in it.
pub const EXECUTION_RESULTS: &str =
    "(SELECT * FROM bifrost.verification.executions WHERE result_id IS NOT NULL)";

/// Driving scope for the canonical selected-execution relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionSelectionMode<'a> {
    /// Verify search, summary, and facet queries scoped by admission in
    /// `[from_param, to_param)`, with no completion bound, so a result
    /// completed after the window stays attached.
    RecordedRange {
        /// Positional placeholder for the inclusive start instant (e.g. `"$1"`).
        from_param: &'a str,
        /// Positional placeholder for the exclusive end instant (e.g. `"$2"`).
        to_param: &'a str,
    },
    /// Home starter verification outcomes scoped by result `ended_at` in
    /// `[from_param, to_param)`. Retains executions recorded before the window
    /// that completed inside it.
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

/// Builder for the canonical `executions` (or `selected_results`) CTE
/// shared across Verification and Home analytics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionSelection<'a> {
    /// Driving scope of the one scan.
    mode: ExecutionSelectionMode<'a>,
    /// Whether to project optional pull-request review columns via a left join.
    include_reviews: bool,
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
        }
    }

    /// Select all executions belonging to one binding identifier placeholder.
    #[must_use]
    pub const fn binding_history(binding_id_param: &'a str) -> Self {
        Self {
            mode: ExecutionSelectionMode::BindingHistory { binding_id_param },
            include_reviews: false,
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

    /// Emit the `WITH ...` CTE clause defining the selected relation:
    /// `selected_results` for [`ExecutionSelectionMode::CompletedRange`], and
    /// `executions` for every other mode.
    ///
    /// Either takes one scan of [`VERIFY_EXECUTIONS`], whose `admission_at` is
    /// the relation's `recorded_at`.
    #[must_use]
    pub fn cte_sql(&self) -> String {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves recorded-range selection joins the PR reviews only when
    /// requested.
    ///
    /// # Panics
    /// Panics if review joins leak into plain queries.
    #[test]
    fn recorded_range_omits_reviews_unless_requested() {
        let plain = ExecutionSelection::recorded_range("$1", "$2").cte_sql();
        assert!(!plain.contains(VERIFY_PR_REVIEWS));
        let reviewed = ExecutionSelection::recorded_range("$1", "$2")
            .with_reviews(true)
            .cte_sql();
        assert!(reviewed.contains(VERIFY_PR_REVIEWS));
        assert!(reviewed.contains("AS pull_request"));
    }

    /// Every selection takes one scan of the published lifecycles, bounded by
    /// admission alone, so no selection duplicates an execution or drops one
    /// that completed after its window.
    ///
    /// # Panics
    /// Panics when a selection reads another table or bounds completion.
    #[test]
    fn a_published_lifecycle_answers_every_selection_in_one_scan() {
        for (selection, scope) in [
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
            let sql = selection.cte_sql();
            assert!(sql.ends_with(scope), "{sql}");
            assert_eq!(sql.matches("bifrost.verification.").count(), 1, "{sql}");
        }
        let completed = ExecutionSelection::completed_range("$1", "$2").cte_sql();
        assert_eq!(completed.matches("bifrost.").count(), 1, "{completed}");
        assert!(completed.contains(VERIFY_EXECUTIONS), "{completed}");
        assert!(completed.contains("result_id IS NOT NULL"), "{completed}");
    }
}
