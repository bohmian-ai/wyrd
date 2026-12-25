//! Scoring of one execution's drift requirements over an authorized window.
//!
//! The host reads the window; [`WindowScores`] scores each requirement once
//! and yields the wire report, or the reason it could not be scored, that
//! evaluation judges.

use std::collections::BTreeMap;

use arrow::record_batch::RecordBatch;
use wyrd_spec::card::drift::{DriftMethod, DriftProfile, DriftSpec};
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::{self, TaskId};

use crate::baseline::{FittedBaseline, score_drift};
use crate::report::DriftReport;

/// The window evidence of one execution's drift checks and its scores.
///
/// A requirement is scored either by the host, from server-side aggregates
/// ([`WindowScores::with_report`]), or here from raw samples and fitted state
/// when [`WindowScores::finish`] runs; the host's report wins.
#[derive(Debug, Default)]
pub struct WindowScores {
    /// Fitted state keyed by the globally unique requirement ID.
    baselines: BTreeMap<TaskId, FittedBaseline>,
    /// Window samples keyed by samples slot.
    samples: BTreeMap<SlotName, RecordBatch>,
    /// Finished scores: the wire report, or why there is none.
    scores: BTreeMap<TaskId, Result<verification::DriftReport, String>>,
}

impl WindowScores {
    /// Evidence for one window: fitted state per requirement and samples per
    /// slot. A requirement without fitted state is unready, except Custom,
    /// which has no fit phase.
    #[must_use]
    pub fn new(
        baselines: BTreeMap<TaskId, FittedBaseline>,
        samples: BTreeMap<SlotName, RecordBatch>,
    ) -> Self {
        Self {
            baselines,
            samples,
            scores: BTreeMap::new(),
        }
    }

    /// Take `report`, scored by the host from server-side window aggregates,
    /// as the score of `requirement` instead of its raw samples.
    ///
    /// The host owns reading, completeness, and scoring through this crate's
    /// aggregate scorers; an unscorable window is [`DriftReport::unscored`].
    #[must_use]
    pub fn with_report(mut self, requirement: TaskId, report: DriftReport) -> Self {
        self.scores.insert(requirement, wire(report));
        self
    }

    /// Score every drift requirement of `spec` that has no report yet and
    /// return all scores by requirement.
    ///
    /// An unready baseline and any scoring refusal are the reason in place of
    /// a report. A requirement whose slot has no samples has no score.
    #[must_use]
    pub fn finish(
        mut self,
        spec: &VerifierSpec,
    ) -> BTreeMap<TaskId, Result<verification::DriftReport, String>> {
        for (requirement, check) in spec.drift_checks() {
            if self.scores.contains_key(requirement) {
                continue;
            }
            let Some(samples) = check.on.slot().and_then(|slot| self.samples.get(slot)) else {
                continue;
            };
            let score = self.score(requirement, samples, &check.spec).and_then(wire);
            self.scores.insert(requirement.clone(), score);
        }
        self.scores
    }

    /// Score `samples` against the fitted state of `requirement`.
    ///
    /// A Custom window with a null measurement of its configured metric is
    /// the unscored report, since the Custom scorer would otherwise average
    /// only the non-null rows; nulls in other columns do not matter.
    ///
    /// # Errors
    /// Returns why there is no report: the baseline is not ready, or the
    /// scorer refused the samples.
    fn score(
        &self,
        requirement: &TaskId,
        samples: &RecordBatch,
        spec: &DriftSpec,
    ) -> Result<DriftReport, String> {
        if let Some(DriftProfile::Custom(profile)) = &spec.profile
            && samples
                .column_by_name(&profile.metric_name)
                .is_some_and(|column| column.null_count() > 0)
        {
            return Ok(DriftReport::unscored(spec.method));
        }
        let baseline = match spec.method {
            DriftMethod::Custom => &FittedBaseline::Custom,
            DriftMethod::Psi | DriftMethod::Spc => {
                self.baselines.get(requirement).ok_or_else(|| {
                    format!(
                        "the fitted baseline of `{}` is not ready",
                        requirement.as_str()
                    )
                })?
            }
        };
        score_drift(baseline, samples, spec).map_err(|error| error.to_string())
    }
}

/// The wire form of `report`, moving its features; a non-finite score or
/// threshold, as of an inconclusive feature, becomes an absent value.
///
/// # Errors
/// Returns the missing-report reason when a feature's evidence cannot be
/// encoded as JSON.
fn wire(report: DriftReport) -> Result<verification::DriftReport, String> {
    let finite = |value: f64| value.is_finite().then_some(value);
    let features = report
        .features
        .into_iter()
        .map(|(name, feature)| {
            Ok((
                name,
                verification::FeatureDriftReport {
                    feature: feature.feature,
                    score: finite(feature.score),
                    threshold: finite(feature.threshold),
                    verdict: feature.verdict.into(),
                    evidence: feature.evidence.map(serde_json::to_value).transpose()?,
                },
            ))
        })
        .collect::<Result<_, serde_json::Error>>()
        .map_err(|_| "the drift report cannot be encoded".to_owned())?;
    Ok(verification::DriftReport {
        method: report.method,
        features,
        verdict: report.verdict.into(),
    })
}

#[cfg(test)]
mod tests {
    //! Window scoring over real Arrow samples and fitted baselines.

    use std::sync::Arc;

    use arrow::array::{ArrayRef, Float64Array, StringArray};
    use serde_json::{Value, json};
    use wyrd_spec::ids::FeatureName;
    use wyrd_spec::verification::DriftVerdict;

    use super::*;
    use crate::{FeatureDriftReport, fit_baseline};

    /// A batch of the named columns.
    ///
    /// # Panics
    /// Panics when the columns differ in length.
    fn batch(columns: Vec<(&str, ArrayRef)>) -> RecordBatch {
        RecordBatch::try_from_iter_with_nullable(
            columns
                .into_iter()
                .map(|(name, column)| (name, column, true)),
        )
        .expect("sample batch")
    }

    /// A one-column numeric batch.
    fn numbers(column: &str, values: impl IntoIterator<Item = f64>) -> RecordBatch {
        batch(vec![(
            column,
            Arc::new(Float64Array::from_iter_values(values)),
        )])
    }

    /// A requirement ID.
    ///
    /// # Panics
    /// Panics when `id` is invalid.
    fn task(id: &str) -> TaskId {
        TaskId::new(id).expect("id")
    }

    /// A samples slot name.
    ///
    /// # Panics
    /// Panics when `name` is invalid.
    fn slot(name: &str) -> SlotName {
        SlotName::new(name).expect("slot")
    }

    /// A Custom requirement alerting 5.0 away from `baseline` for `ms`.
    fn custom(id: &str, slot: &str, baseline: f64) -> Value {
        json!({"id": id, "statement": id, "check": {
            "kind": "drift", "on": format!("inputs.{slot}"), "condition": {"kind": "Statistical"},
            "method": "Custom", "signal": {"kind": "Metric", "name": "ms"},
            "profile": {"kind": "Custom", "metric_name": "ms", "baseline_value": baseline, "alert_threshold": 5.0}
        }})
    }

    /// A PSI requirement over feature `x`.
    fn psi(id: &str, slot: &str) -> Value {
        json!({"id": id, "statement": id, "check": {
            "kind": "drift", "on": format!("inputs.{slot}"), "condition": {"kind": "Statistical"},
            "method": "Psi",
            "signal": {"kind": "Distribution", "baseline_ref": {"kind": "Data", "name": "train", "version": "1.0.0"}, "features": ["x"]},
            "profile": {"kind": "Psi", "binning_strategy": {"kind": "EqualWidth", "n_bins": 4}, "threshold": {"kind": "Fixed", "value": 0.2}}
        }})
    }

    /// A valid Verifier over samples `slots` of one feature each.
    ///
    /// # Panics
    /// Panics when the Verifier is invalid.
    fn verifier(slots: &[(&str, &str)], requirements: &[Value]) -> VerifierSpec {
        let inputs: serde_json::Map<String, Value> = slots
            .iter()
            .map(|(slot, feature)| {
                (
                    (*slot).to_owned(),
                    json!({"type": "samples", "features": [feature]}),
                )
            })
            .collect();
        let spec: VerifierSpec =
            serde_json::from_value(json!({"inputs": inputs, "requirements": requirements}))
                .expect("Verifier");
        spec.validate().expect("valid Verifier");
        spec
    }

    /// The PSI baseline of `spec`'s first drift check over a uniform sample.
    ///
    /// # Panics
    /// Panics when `spec` has no drift check or the fit fails.
    fn fitted(spec: &VerifierSpec) -> FittedBaseline {
        let (_, check) = spec.drift_checks().next().expect("drift check");
        let uniform = numbers("x", (0..200).map(|i| f64::from(i % 100)));
        fit_baseline(&uniform, &check.spec).expect("fitted baseline")
    }

    /// PSI samples score against their own requirement's fitted state and keep
    /// its evidence, too few rows are the unscored report, an
    /// unready baseline keeps its reason, and an unrecorded slot has no score.
    ///
    /// # Panics
    /// Panics when a score, its evidence, or a reason differs.
    #[test]
    fn samples_score_against_the_requirements_own_baseline() {
        let spec = verifier(
            &[("shifted", "x"), ("few", "x"), ("unrecorded", "x")],
            &[
                psi("shift", "shifted"),
                psi("unready", "shifted"),
                psi("few", "few"),
                psi("none", "unrecorded"),
            ],
        );
        let baseline = fitted(&spec);
        let scores = WindowScores::new(
            BTreeMap::from([
                (task("shift"), baseline.clone()),
                (task("few"), baseline.clone()),
                (task("none"), baseline),
            ]),
            BTreeMap::from([
                (
                    slot("shifted"),
                    numbers("x", (0..200).map(|i| f64::from(75 + i % 25))),
                ),
                (slot("few"), numbers("x", (0..10).map(f64::from))),
            ]),
        )
        .finish(&spec);

        let x = FeatureName::new("x").expect("feature");
        let shifted = scores[&task("shift")].as_ref().expect("report");
        assert_eq!(shifted.verdict, DriftVerdict::Drift);
        let feature = &shifted.features[&x];
        let score = feature.score.expect("numeric score");
        let threshold = feature.threshold.expect("numeric threshold");
        assert!(score > threshold, "{feature:?}");
        assert_eq!(
            feature.evidence.as_ref().expect("evidence")["Psi"]["sample"],
            200
        );
        let few = scores[&task("few")].as_ref().expect("report");
        assert_eq!(few.verdict, DriftVerdict::Inconclusive);
        assert!(few.features.is_empty());
        assert_eq!(
            scores[&task("unready")],
            Err("the fitted baseline of `unready` is not ready".to_owned())
        );
        assert!(!scores.contains_key(&task("none")));
    }

    /// A supplied report is the score even when samples would score the same
    /// requirement differently, and its non-finite numbers become absent.
    ///
    /// # Panics
    /// Panics when the samples are scored instead or a number differs.
    #[test]
    fn a_supplied_report_wins_over_samples() {
        let spec = verifier(&[("steady", "ms")], &[custom("steady", "steady", 100.0)]);
        let samples = || BTreeMap::from([(slot("steady"), numbers("ms", [100.0]))]);
        let scored = WindowScores::new(BTreeMap::new(), samples()).finish(&spec);
        assert_eq!(
            scored[&task("steady")].as_ref().expect("report").verdict,
            DriftVerdict::NoDrift
        );

        let ms = FeatureName::new("ms").expect("feature");
        let report = DriftReport {
            method: DriftMethod::Custom,
            features: BTreeMap::from([(
                ms.clone(),
                FeatureDriftReport {
                    feature: ms.clone(),
                    score: f64::NAN,
                    threshold: 5.0,
                    verdict: crate::DriftVerdict::Inconclusive,
                    evidence: None,
                },
            )]),
            verdict: crate::DriftVerdict::Inconclusive,
        };
        let supplied = WindowScores::new(BTreeMap::new(), samples())
            .with_report(task("steady"), report)
            .finish(&spec);
        let supplied = supplied[&task("steady")].as_ref().expect("report");
        assert_eq!(supplied.verdict, DriftVerdict::Inconclusive);
        assert_eq!(supplied.features[&ms].score, None);
        assert_eq!(supplied.features[&ms].threshold, Some(5.0));
    }

    /// A null in the configured Custom metric leaves the window unscored
    /// rather than passing on the non-null mean; nulls in other columns do
    /// not matter, complete windows score either way, and a missing metric
    /// column keeps the scorer's refusal.
    ///
    /// # Panics
    /// Panics when a report or reason differs.
    #[test]
    fn custom_drift_needs_complete_measurements() {
        let spec = verifier(
            &[("holes", "ms"), ("noted", "ms"), ("renamed", "ms")],
            &[
                custom("holes", "holes", 100.0),
                custom("noted", "noted", 100.0),
                custom("noted-slow", "noted", 50.0),
                custom("renamed", "renamed", 100.0),
            ],
        );
        let holes: ArrayRef = Arc::new(Float64Array::from(vec![Some(100.0), None]));
        let noted: ArrayRef = Arc::new(Float64Array::from(vec![99.0, 101.0]));
        let notes: ArrayRef = Arc::new(StringArray::from(vec![None::<&str>, None]));
        let scores = WindowScores::new(
            BTreeMap::new(),
            BTreeMap::from([
                (slot("holes"), batch(vec![("ms", holes)])),
                (slot("noted"), batch(vec![("ms", noted), ("note", notes)])),
                (slot("renamed"), numbers("latency", [100.0])),
            ]),
        )
        .finish(&spec);

        let holes = scores[&task("holes")].as_ref().expect("report");
        assert_eq!(holes.verdict, DriftVerdict::Inconclusive);
        assert!(holes.features.is_empty());
        for (id, verdict) in [
            ("noted", DriftVerdict::NoDrift),
            ("noted-slow", DriftVerdict::Drift),
        ] {
            assert_eq!(scores[&task(id)].as_ref().expect("report").verdict, verdict);
        }
        let refusal = scores[&task("renamed")].as_ref().expect_err("refusal");
        assert!(refusal.contains("ms"), "{refusal}");
    }
}
