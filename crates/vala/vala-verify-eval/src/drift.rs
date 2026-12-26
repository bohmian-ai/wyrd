//! Judgment of a Verifier's `drift` checks from already scored reports.
//!
//! The host reads and scores a window through `vala-drift` before the graph
//! runs, and hands its typed reports or missing-data reasons over as one
//! [`DriftChecks`] per execution. This module only maps them onto the
//! requirement result; it never sees samples or fitted state.

use std::collections::{BTreeMap, BTreeSet};

use wyrd_spec::card::verifier::DriftCheck;
use wyrd_spec::verification::execution::{CallProvenance, RequirementDetail, Verdict};
use wyrd_spec::verification::{
    DriftReport, DriftVerdict, DriftWindow, TaskId, VerificationVerdict,
};

use crate::block::CheckOutput;

/// The scored evidence of one execution's drift checks; the default holds
/// none, as for an execution with no scheduled window.
#[derive(Debug, Clone, Default)]
pub struct DriftChecks {
    /// The scored sample window, recorded as each check's provenance.
    window: Option<DriftWindow>,
    /// Each requirement's report, or why its window could not be scored.
    scores: BTreeMap<TaskId, Result<DriftReport, String>>,
}

impl DriftChecks {
    /// The `scores` of `window` by globally unique requirement ID: a report,
    /// or the reason its data could not be scored.
    #[must_use]
    pub fn new(
        window: Option<DriftWindow>,
        scores: BTreeMap<TaskId, Result<DriftReport, String>>,
    ) -> Self {
        Self { window, scores }
    }

    /// Judge one drift requirement, naming the scored window as provenance.
    ///
    /// A report maps `NoDrift` to passed, `Drift` to failed and
    /// `Inconclusive` to inconclusive, and stays as the result's detail. A
    /// missing-data reason is inconclusive with that reason, and a requirement
    /// with no score is inconclusive because its slot has no samples.
    ///
    /// The score moves into the result, so judge each requirement once.
    #[must_use]
    pub fn judge(&mut self, requirement: &TaskId, check: &DriftCheck) -> CheckOutput {
        let (outcome, reason, detail) = match self.scores.remove(requirement) {
            Some(Ok(report)) => {
                let (outcome, reason) = Self::summarize(&report);
                (outcome, reason, Some(RequirementDetail::Drift(report)))
            }
            Some(Err(reason)) => (VerificationVerdict::Inconclusive, reason, None),
            None => (
                VerificationVerdict::Inconclusive,
                format!("no samples were recorded for `{}`", check.on),
                None,
            ),
        };
        CheckOutput {
            verdict: Verdict {
                outcome,
                reason,
                citations: Vec::new(),
                data: None,
            },
            actual: None,
            detail,
            provenance: Some(CallProvenance::Drift {
                window: self.window,
            }),
            consumed: BTreeSet::new(),
        }
    }

    /// The outcome of `report` and its drifted feature count as the reason.
    fn summarize(report: &DriftReport) -> (VerificationVerdict, String) {
        let drifted = report
            .features
            .values()
            .filter(|feature| feature.verdict == DriftVerdict::Drift)
            .count();
        let outcome = match report.verdict {
            DriftVerdict::NoDrift => VerificationVerdict::Passed,
            DriftVerdict::Drift => VerificationVerdict::Failed,
            DriftVerdict::Inconclusive => VerificationVerdict::Inconclusive,
        };
        let reason = format!(
            "{drifted} of {} features drifted ({:?})",
            report.features.len(),
            report.verdict
        );
        (outcome, reason)
    }
}

#[cfg(test)]
mod tests {
    //! Requirement results of typed reports and missing-data reasons.

    use serde_json::{Value, json};

    use super::*;

    /// A one-day window.
    ///
    /// # Panics
    /// Panics when the fixture does not decode.
    fn window() -> DriftWindow {
        serde_json::from_value(json!({
            "start": "2026-10-01T00:00:00Z", "end": "2026-10-02T00:00:00Z"
        }))
        .expect("window")
    }

    /// A Custom check over `inputs.latency`.
    ///
    /// # Panics
    /// Panics when the fixture does not decode.
    fn check() -> DriftCheck {
        serde_json::from_value(json!({
            "on": "inputs.latency", "method": "Custom",
            "signal": {"kind": "Metric", "name": "ms"},
            "condition": {"kind": "Statistical"},
            "profile": {"kind": "Custom", "metric_name": "ms", "baseline_value": 1.0, "alert_threshold": 5.0}
        }))
        .expect("drift check")
    }

    /// A PSI report over `features` with an aggregate `verdict`.
    ///
    /// # Panics
    /// Panics when the fixture does not decode.
    fn report(features: Value, verdict: &str) -> DriftReport {
        serde_json::from_value(json!({
            "method": "Psi", "features": features, "verdict": verdict
        }))
        .expect("report")
    }

    /// The result of the requirement `shift` whose window scored `score`.
    ///
    /// # Panics
    /// Panics when the requirement ID is invalid.
    fn judged(score: Option<Result<DriftReport, String>>) -> CheckOutput {
        let id = TaskId::new("shift").expect("id");
        let scores = score.map(|score| (id.clone(), score)).into_iter().collect();
        DriftChecks::new(Some(window()), scores).judge(&id, &check())
    }

    /// Each report verdict maps to its outcome, counts only the drifted
    /// features, and keeps the whole report as detail and the window as
    /// provenance; an unscored report has no features but is still detail.
    ///
    /// # Panics
    /// Panics when an outcome, count, detail, or window differs.
    #[test]
    fn drift_reports_map_to_verdict_counts_detail_and_window() {
        let steady = json!({"feature": "y", "score": 0.1, "threshold": 0.2, "verdict": "NoDrift"});
        let shifted = json!({"feature": "x", "score": 0.9, "threshold": 0.2, "verdict": "Drift"});
        for (report, outcome, reason) in [
            (
                report(json!({"x": shifted, "y": steady}), "Drift"),
                VerificationVerdict::Failed,
                "1 of 2 features drifted (Drift)",
            ),
            (
                report(json!({"y": steady}), "NoDrift"),
                VerificationVerdict::Passed,
                "0 of 1 features drifted (NoDrift)",
            ),
            (
                report(json!({}), "Inconclusive"),
                VerificationVerdict::Inconclusive,
                "0 of 0 features drifted (Inconclusive)",
            ),
        ] {
            let output = judged(Some(Ok(report.clone())));
            assert_eq!(output.verdict.outcome, outcome);
            assert_eq!(output.verdict.reason, reason);
            assert_eq!(output.detail, Some(RequirementDetail::Drift(report)));
            assert_eq!(
                output.provenance,
                Some(CallProvenance::Drift {
                    window: Some(window())
                })
            );
        }
    }

    /// Missing data is inconclusive without detail: the scorer's reason is
    /// kept, a requirement nothing scored names its slot, and both still name
    /// the window.
    ///
    /// # Panics
    /// Panics when a reason, detail, or window differs.
    #[test]
    fn missing_drift_data_keeps_its_reason_and_window() {
        for (score, reason) in [
            (
                Some(Err("the fitted baseline is not ready".to_owned())),
                "the fitted baseline is not ready",
            ),
            (None, "no samples were recorded for `inputs.latency`"),
        ] {
            let output = judged(score);
            assert_eq!(output.verdict.outcome, VerificationVerdict::Inconclusive);
            assert_eq!(output.verdict.reason, reason);
            assert_eq!(output.detail, None);
            assert_eq!(
                output.provenance,
                Some(CallProvenance::Drift {
                    window: Some(window())
                })
            );
        }
    }
}
