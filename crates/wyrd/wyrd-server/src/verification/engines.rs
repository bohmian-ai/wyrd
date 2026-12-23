//! The typed outcome of one queued Verifier execution.
//!
//! [`VerifierRunner`](super::runner::VerifierRunner) runs every claimed
//! execution through the one building-block engine and maps its result to an
//! [`EngineOutcome`]; the runner turns every outcome into exactly one fenced
//! lifecycle transition. The helpers here derive the bounded Operator failure
//! context from a completed [`ExecutedOutcome`].

use std::collections::BTreeSet;

use wyrd_spec::card::operator::DriftCounts;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::execution::{
    CallProvenance, ExecutedOutcome, RequirementDetail, RequirementOutcome, StepStatus,
};
use wyrd_spec::verification::state::ApprovalOccurrence;
use wyrd_spec::verification::{DriftVerdict, VerificationError};
use wyrd_sql::queries::verifier_executions::TerminalStatus;

use crate::components::github::extraction::PULL_REQUEST_EXTRACT_VERSION;

/// The typed result of one engine execution.
///
/// The runner maps each variant to exactly one transition: `Completed`
/// stages the result and completes, `Retry` reschedules the same execution
/// and input within its attempt budget, `Deferred` requeues after one poll
/// interval without charging an attempt, `Parked` persists the waiting
/// state and requeues the same execution without charging an attempt, and
/// `Terminal` settles without a verdict.
#[derive(Debug, PartialEq)]
pub enum EngineOutcome {
    /// The engine produced a verdict and its breakdown.
    Completed(vala_verify::blocks::Retained<ExecutedOutcome>),
    /// A transient failure; the same execution and frozen input may be
    /// attempted again.
    Retry(VerificationError),
    /// Bifrost refused an input read, or the process refused a hosted block
    /// a Python worker or workspace, at admission. That is backpressure from
    /// shared capacity, not a failure of this execution, so it waits one poll
    /// interval and tries again without spending an attempt.
    Deferred(VerificationError),
    /// Every runnable step settled and the rest read deferred inputs not yet
    /// published or wait on undecided approval occurrences, both named here.
    /// The execution releases its compute and waits for the publication or
    /// decision, or its deadline.
    Parked(BTreeSet<SlotName>, Vec<ApprovalOccurrence>),
    /// A terminal failure that carries no verdict.
    Terminal(TerminalStatus, VerificationError),
}

/// The bounded human-readable summary frozen into each Operator failure
/// context.
///
/// Only the verdict and requirement counts: never actual values, citations,
/// or step output. Settlement clips it to the Operator summary bound.
#[must_use]
pub fn summary(outcome: &ExecutedOutcome) -> String {
    let failed = outcome
        .requirements
        .iter()
        .filter(|requirement| requirement.result.outcome == RequirementOutcome::Failed)
        .count();
    format!(
        "Verdict {}: {failed} of {} requirements failed.",
        <&str>::from(outcome.verdict),
        outcome.requirements.len()
    )
}

/// The feature counts of the outcome's one drift requirement, frozen beside
/// [`summary`] into each Operator failure context.
///
/// `None` unless exactly one requirement carries drift detail, since the
/// `drift.*` template fields name a single check.
#[must_use]
pub fn drift_counts(outcome: &ExecutedOutcome) -> Option<DriftCounts> {
    let mut reports = outcome.requirements.iter().filter_map(|requirement| {
        requirement
            .result
            .detail
            .as_ref()
            .map(|RequirementDetail::Drift(report)| report)
    });
    let report = reports.next()?;
    if reports.next().is_some() {
        return None;
    }
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    Some(DriftCounts {
        drifted_features: count(
            report
                .features
                .values()
                .filter(|feature| feature.verdict == DriftVerdict::Drift)
                .count(),
        ),
        total_features: count(report.features.len()),
    })
}

/// Whether `outcome` extracted its pull request source: some step succeeded
/// with the pull_request extractor's server-assigned provenance.
///
/// Recorded with the completion as the execution's eligibility to be a later
/// head's incremental review baseline. The judgment's verdict plays no part:
/// a failed or inconclusive review of extracted source still counts, and a
/// failed extraction never does.
#[must_use]
pub fn pr_source_extracted(outcome: &ExecutedOutcome) -> bool {
    outcome.steps.iter().any(|step| {
        step.status == StepStatus::Succeeded
            && matches!(
                &step.provenance,
                Some(CallProvenance::Extract { version }) if version == PULL_REQUEST_EXTRACT_VERSION
            )
    })
}

#[cfg(test)]
mod tests {
    //! Operator failure context derived from an outcome.

    use std::collections::BTreeMap;

    use wyrd_spec::card::drift::DriftMethod;
    use wyrd_spec::card::verifier::Check;
    use wyrd_spec::verification::TaskId;
    use wyrd_spec::verification::execution::{ExecutedRequirement, RequirementResult};
    use wyrd_spec::verification::{DriftReport, VerificationVerdict};

    use super::*;

    /// One failed requirement with optional drift detail.
    ///
    /// # Panics
    /// Panics when `id` is not a valid task id; every caller passes a static
    /// identifier literal.
    fn requirement(id: &str, detail: Option<RequirementDetail>) -> ExecutedRequirement {
        ExecutedRequirement {
            result: RequirementResult {
                lineage: None,
                id: TaskId::new(id).expect("valid task id"),
                step: None,
                item_index: None,
                iteration_index: None,
                statement: id.to_owned(),
                outcome: RequirementOutcome::Failed,
                reason: "failed".to_owned(),
                actual: None,
                citations: Vec::new(),
                rejected_citations: Vec::new(),
                data: None,
                detail,
            },
            check: serde_json::from_value::<Check>(serde_json::json!({
                "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": true
            }))
            .expect("assert check decodes"),
            provenance: None,
            tool_calls: Vec::new(),
        }
    }

    /// An empty drift report detail.
    fn drift() -> RequirementDetail {
        RequirementDetail::Drift(DriftReport {
            method: DriftMethod::Custom,
            features: BTreeMap::new(),
            verdict: DriftVerdict::Drift,
        })
    }

    /// An abstention neither supplies a drift report nor obscures a sibling's report.
    ///
    /// # Panics
    /// Panics if the recorded detail cannot be decoded or changes Operator counts.
    #[test]
    fn abstention_preserves_the_single_drift_report() {
        let detail = serde_json::from_value(serde_json::json!("abstention"))
            .expect("recorded abstention detail");
        let mut claim = requirement("claim", Some(detail));
        claim.result.outcome = RequirementOutcome::Inconclusive;
        let mut outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Inconclusive,
            requirements: vec![claim],
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        assert_eq!(drift_counts(&outcome), None);
        outcome
            .requirements
            .push(requirement("distribution", Some(drift())));
        outcome.verdict = VerificationVerdict::Failed;
        assert_eq!(
            drift_counts(&outcome),
            Some(DriftCounts {
                drifted_features: 0,
                total_features: 0,
            })
        );
    }

    /// The summary counts failed requirements, and drift counts exist only
    /// for exactly one drift requirement.
    ///
    /// # Panics
    /// Panics when the derived context differs.
    #[test]
    fn failure_context_counts_requirements_and_the_one_drift_check() {
        let mut outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Failed,
            requirements: vec![requirement("a", Some(drift())), requirement("b", None)],
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        assert_eq!(
            summary(&outcome),
            "Verdict failed: 2 of 2 requirements failed."
        );
        assert_eq!(
            drift_counts(&outcome),
            Some(DriftCounts {
                drifted_features: 0,
                total_features: 0
            })
        );
        outcome.requirements.push(requirement("c", Some(drift())));
        assert_eq!(drift_counts(&outcome), None);
    }
}
