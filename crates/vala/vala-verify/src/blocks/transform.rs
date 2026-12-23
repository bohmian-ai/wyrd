//! The built-in conversion of a fixed native decision answer into an Agent
//! check's Verdict.
//!
//! [`VerdictTransformer`] reads the one answer its declared
//! [`VerdictTransform`] selects from the typed provider response the Agent
//! run already holds, applies the policy in memory, and returns the canonical
//! Verdict with the selected native answer as the check's actual value. An
//! answer outside the declared question's native contract is a check error,
//! never a guessed verdict.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Value, json};
use skald_spec::wire::google_decisions::{
    GOOGLE_DECISIONS_MAX_NOUL, GOOGLE_DECISIONS_MIN_NOUL, GoogleDecisionsAnswer,
    GoogleDecisionsResponse,
};
use skald_spec::wire::jev::{JevAnswer, JevResponse};
use skald_spec::{ProviderRequest, ProviderResponse};
use wyrd_spec::card::verifier::transform::{
    DecisionQuestionView, LeafPolicy, QuestionForm, canonical, decision_questions,
};
use wyrd_spec::card::verifier::{
    ChoiceTransform, ProbabilityTransform, ScoreTransform, VerdictTransform,
};
use wyrd_spec::verification::VerificationVerdict;
use wyrd_spec::verification::execution::Verdict;

use super::BlockError;
use crate::operators::evaluate_operator;

/// Applies one Agent check's [`VerdictTransform`] to the decision request
/// the check's Prompt sent.
#[derive(Debug, Clone, Copy)]
pub struct VerdictTransformer<'a> {
    /// The declared policy.
    policy: &'a VerdictTransform,
    /// The bound request whose questions the response answers.
    request: &'a ProviderRequest,
}

/// A check error: the response is unusable for the declared policy.
fn unusable(reason: String) -> BlockError {
    BlockError::Terminal { reason }
}

impl<'a> VerdictTransformer<'a> {
    /// A transformer of `policy` over answers to `request`.
    #[must_use]
    pub const fn new(policy: &'a VerdictTransform, request: &'a ProviderRequest) -> Self {
        Self { policy, request }
    }

    /// The Verdict `response` yields under the policy, and the check's
    /// actual value: for a leaf, the selected native answer as JSON; for
    /// `all`, `{answers, verdicts}` holding each selected native answer
    /// and each question's `{outcome, reason}`.
    ///
    /// The reason states the selected answers and the applied policy; an
    /// `all` reason names every question's outcome. The Verdict cites
    /// nothing, since an answer has no evidence locator. Every selected
    /// answer is judged before an `all` outcome is decided, so a failed
    /// question never hides an unusable one.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a response of another protocol
    /// than the request, a missing selected answer, an answer of another
    /// form than its question, an undeclared Choice label, a non-finite
    /// number, a Noul outside its provider's bounds (`0..1` for Jev,
    /// `0.01..0.99` for Google), a Score outside `0..N-1`, or a present
    /// confidence or probability outside `0..1`.
    pub fn apply(&self, response: &ProviderResponse) -> Result<(Verdict, Value), BlockError> {
        let (Some(request), Some(response)) = (
            decision_questions(self.request),
            Answers::of(self.request, response),
        ) else {
            return Err(unusable(
                "verdict_transform reads only a fixed decision response to its own request"
                    .to_owned(),
            ));
        };
        let (outcome, reason, actual) = match self.policy.leaf() {
            Err(all) => {
                let judged = all
                    .transforms
                    .iter()
                    .map(|leaf| judge(leaf.policy(), &request, response))
                    .collect::<Result<Vec<_>, _>>()?;
                let outcome = judged.iter().map(|judgment| judgment.outcome).fold(
                    VerificationVerdict::Passed,
                    |all, leaf| match (all, leaf) {
                        (VerificationVerdict::Failed, _) | (_, VerificationVerdict::Failed) => {
                            VerificationVerdict::Failed
                        }
                        (VerificationVerdict::Inconclusive, _)
                        | (_, VerificationVerdict::Inconclusive) => {
                            VerificationVerdict::Inconclusive
                        }
                        _ => VerificationVerdict::Passed,
                    },
                );
                let outcomes: Vec<String> = judged
                    .iter()
                    .map(|judgment| format!("'{}' {}", judgment.key, name(judgment.outcome)))
                    .collect();
                let reason = format!(
                    "Selected questions: {}; all of them must pass, so the check {}.",
                    outcomes.join(", "),
                    name(outcome)
                );
                let mut answers = Map::with_capacity(judged.len());
                let mut verdicts = Map::with_capacity(judged.len());
                for judgment in judged {
                    answers.insert(judgment.key.to_owned(), judgment.actual);
                    verdicts.insert(
                        judgment.key.to_owned(),
                        json!({"outcome": name(judgment.outcome), "reason": judgment.reason}),
                    );
                }
                (
                    outcome,
                    reason,
                    json!({"answers": answers, "verdicts": verdicts}),
                )
            }
            Ok(leaf) => {
                let judgment = judge(leaf, &request, response)?;
                (judgment.outcome, judgment.reason, judgment.actual)
            }
        };
        Ok((
            Verdict {
                outcome,
                reason,
                citations: Vec::new(),
                data: None,
            },
            actual,
        ))
    }
}

/// One leaf policy's judgment of its selected answer.
struct Judgment<'a> {
    /// The selected question key.
    key: &'a str,
    /// The selected native answer as JSON, the check's actual value.
    actual: Value,
    /// The leaf outcome.
    outcome: VerificationVerdict,
    /// The factual reason naming the answer and the leaf policy.
    reason: String,
}

/// The answers of one fixed decision response, in its provider's own
/// contract.
#[derive(Clone, Copy)]
enum Answers<'a> {
    /// A Jev `systemone` answer.
    Jev(&'a JevResponse),
    /// A Gemini Decisions answer.
    Google(&'a GoogleDecisionsResponse),
}

/// One selected answer, read from either provider's contract.
enum AnswerView<'a> {
    /// A Noul probability within `bounds`, with Google's confidence.
    Noul {
        noul: f64,
        confidence: Option<f64>,
        bounds: (f64, f64),
    },
    /// A selected Choice label.
    Choice {
        choice: &'a str,
        confidence: f64,
        probabilities: &'a BTreeMap<String, f64>,
    },
    /// A Score on the question's levels.
    Score {
        score: f64,
        confidence: Option<f64>,
        probabilities: Option<&'a BTreeMap<String, f64>>,
    },
}

impl<'a> Answers<'a> {
    /// The answers of `response` when it answers `request`'s protocol.
    fn of(request: &ProviderRequest, response: &'a ProviderResponse) -> Option<Self> {
        match (request, response) {
            (ProviderRequest::JevSystemOne(_), ProviderResponse::JevSystemOne(response)) => {
                Some(Self::Jev(response))
            }
            (ProviderRequest::GeminiDecisions(_), ProviderResponse::GeminiDecisions(response)) => {
                Some(Self::Google(response))
            }
            _ => None,
        }
    }

    /// The view and JSON of the answer to question `key`.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a missing answer or one that does
    /// not encode.
    fn get(self, key: &str) -> Result<(AnswerView<'a>, Value), BlockError> {
        let missing = || {
            unusable(format!(
                "the decision response has no answer to question '{key}'"
            ))
        };
        match self {
            Self::Jev(response) => {
                let answer = response.answers.get(key).ok_or_else(missing)?;
                let view = match answer {
                    JevAnswer::Noul { noul } => AnswerView::Noul {
                        noul: *noul,
                        confidence: None,
                        bounds: (0.0, 1.0),
                    },
                    JevAnswer::Choice {
                        choice,
                        confidence,
                        probabilities,
                    } => AnswerView::Choice {
                        choice,
                        confidence: *confidence,
                        probabilities,
                    },
                    JevAnswer::Score {
                        score,
                        confidence,
                        probabilities,
                        ..
                    } => AnswerView::Score {
                        score: *score,
                        confidence: *confidence,
                        probabilities: probabilities.as_ref(),
                    },
                };
                Ok((view, encode(key, answer)?))
            }
            Self::Google(response) => {
                let answer = response.answers.get(key).ok_or_else(missing)?;
                let view = match answer {
                    GoogleDecisionsAnswer::Noul { noul, confidence } => AnswerView::Noul {
                        noul: *noul,
                        confidence: Some(*confidence),
                        bounds: (GOOGLE_DECISIONS_MIN_NOUL, GOOGLE_DECISIONS_MAX_NOUL),
                    },
                    GoogleDecisionsAnswer::Choice {
                        choice,
                        confidence,
                        probabilities,
                    } => AnswerView::Choice {
                        choice,
                        confidence: *confidence,
                        probabilities,
                    },
                    GoogleDecisionsAnswer::Score {
                        score,
                        confidence,
                        probabilities,
                        ..
                    } => AnswerView::Score {
                        score: *score,
                        confidence: Some(*confidence),
                        probabilities: Some(probabilities),
                    },
                };
                Ok((view, encode(key, answer)?))
            }
        }
    }
}

/// Judge the answer `answers` give the question leaf `policy` selects from
/// `questions`.
///
/// # Errors
/// Returns [`BlockError::Terminal`] as [`VerdictTransformer::apply`] does.
fn judge<'a>(
    policy: LeafPolicy<'a>,
    questions: &BTreeMap<&str, DecisionQuestionView<'_>>,
    answers: Answers<'_>,
) -> Result<Judgment<'a>, BlockError> {
    let key = policy.question();
    let question = questions
        .get(key)
        .ok_or_else(|| unusable(format!("the Prompt declares no question '{key}'")))?;
    let (answer, actual) = answers.get(key)?;
    let out_of_unit = || {
        unusable(format!(
            "the answer to question '{key}' has a confidence or probability outside 0..1"
        ))
    };
    let (outcome, reason) = match (policy, question.form, question.labels, answer) {
        (
            LeafPolicy::Choice(policy),
            QuestionForm::Choice,
            Some(labels),
            AnswerView::Choice {
                choice,
                confidence,
                probabilities,
            },
        ) => {
            if !labels.contains_key(choice) {
                return Err(unusable(format!(
                    "the answer to question '{key}' selected an option the question does not declare"
                )));
            }
            if !unit(confidence) || !probabilities.values().all(|p| unit(*p)) {
                return Err(out_of_unit());
            }
            choose(policy, key, choice, confidence)?
        }
        (
            LeafPolicy::Probability(policy),
            QuestionForm::Noul,
            _,
            AnswerView::Noul {
                noul,
                confidence,
                bounds: (low, high),
            },
        ) => {
            if !noul.is_finite() || !(low..=high).contains(&noul) {
                return Err(unusable(format!(
                    "the answer to question '{key}' has a probability outside {low}..{high}"
                )));
            }
            if !confidence.is_none_or(unit) {
                return Err(out_of_unit());
            }
            threshold(policy, key, noul)
        }
        (
            LeafPolicy::Score(policy),
            QuestionForm::Score,
            _,
            AnswerView::Score {
                score,
                confidence,
                probabilities,
            },
        ) => {
            if !confidence.is_none_or(unit)
                || !probabilities
                    .iter()
                    .flat_map(|p| p.values())
                    .all(|p| unit(*p))
            {
                return Err(out_of_unit());
            }
            grade(policy, key, score, question.levels.unwrap_or_default())?
        }
        _ => {
            return Err(unusable(format!(
                "the answer to question '{key}' is not the {} answer its policy reads",
                policy.form().as_str()
            )));
        }
    };
    Ok(Judgment {
        key,
        actual,
        outcome,
        reason,
    })
}

/// The native `answer` to question `key` as JSON.
///
/// # Errors
/// Returns [`BlockError::Terminal`] when the answer does not encode.
fn encode(key: &str, answer: &impl Serialize) -> Result<Value, BlockError> {
    serde_json::to_value(answer)
        .map_err(|_| unusable(format!("the answer to question '{key}' is not JSON")))
}

/// Whether `value` is a finite number within `0..=1`.
fn unit(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

/// The outcome of a Choice `label`: its mapped outcome, or the canonical
/// label itself without a map.
///
/// # Errors
/// Returns [`BlockError::Terminal`] for a label the map or the canonical
/// outcomes do not name.
fn choose(
    policy: &ChoiceTransform,
    key: &str,
    label: &str,
    confidence: f64,
) -> Result<(VerificationVerdict, String), BlockError> {
    let selected = format!("Question '{key}' selected '{label}' (confidence {confidence})");
    match &policy.outcomes {
        None => canonical(label)
            .map(|outcome| (outcome, format!("{selected}.")))
            .ok_or_else(|| {
                unusable(format!(
                    "the answer to question '{key}' is not passed, failed, or inconclusive"
                ))
            }),
        Some(outcomes) => outcomes
            .get(label)
            .map(|outcome| {
                (
                    *outcome,
                    format!("{selected}, which the policy maps to {}.", name(*outcome)),
                )
            })
            .ok_or_else(|| {
                unusable(format!(
                    "the answer to question '{key}' selected an option the policy does not map"
                ))
            }),
    }
}

/// The outcome of a Noul probability `noul` that the question holds.
fn threshold(policy: &ProbabilityTransform, key: &str, noul: f64) -> (VerificationVerdict, String) {
    let ProbabilityTransform {
        expected,
        pass_at,
        fail_at,
        ..
    } = *policy;
    let q = if expected { noul } else { 1.0 - noul };
    let (outcome, verdict) = if q >= pass_at {
        (
            VerificationVerdict::Passed,
            format!("at least pass_at {pass_at}"),
        )
    } else if q <= fail_at {
        (
            VerificationVerdict::Failed,
            format!("at most fail_at {fail_at}"),
        )
    } else {
        (
            VerificationVerdict::Inconclusive,
            format!("between fail_at {fail_at} and pass_at {pass_at}"),
        )
    };
    (
        outcome,
        format!(
            "Question '{key}' answered true with probability {noul}; the expected answer {expected} has probability {q}, {verdict}."
        ),
    )
}

/// The outcome of Score `score` on a scale of `levels` levels.
///
/// # Errors
/// Returns [`BlockError::Terminal`] for a non-finite score or one outside
/// `0..levels-1`.
fn grade(
    policy: &ScoreTransform,
    key: &str,
    score: f64,
    levels: usize,
) -> Result<(VerificationVerdict, String), BlockError> {
    let top = levels.saturating_sub(1) as f64;
    if !score.is_finite() || !(0.0..=top).contains(&score) {
        return Err(unusable(format!(
            "the answer to question '{key}' has a score outside its levels 0 to {top}"
        )));
    }
    let (observed, expected) = (json!(score), json!(policy.expected));
    let held = evaluate_operator(&observed, &policy.operator, &expected)
        .map_err(|_| {
            unusable(format!(
                "the score policy for question '{key}' cannot compare"
            ))
        })?
        .passed;
    let operator = policy.operator.discriminator();
    let (outcome, verb) = if held {
        (VerificationVerdict::Passed, "holds")
    } else {
        (VerificationVerdict::Failed, "does not hold")
    };
    Ok((
        outcome,
        format!(
            "Question '{key}' scored {score} on levels 0 to {top}; {operator} {} {verb}.",
            policy.expected
        ),
    ))
}

/// The wire name of `outcome`.
const fn name(outcome: VerificationVerdict) -> &'static str {
    match outcome {
        VerificationVerdict::Passed => "passed",
        VerificationVerdict::Failed => "failed",
        VerificationVerdict::Inconclusive => "inconclusive",
    }
}

#[cfg(test)]
mod tests {
    //! Every leaf policy's boundaries and every unusable answer.

    use std::collections::BTreeMap;

    use serde_json::json;
    use skald_spec::wire::jev::{JevRequest, JevResponse};
    use wyrd_spec::verification::ComparisonOperator;

    use super::*;

    /// The request asking `refund` (Choice), `billing` (Noul), and
    /// `compliance` (Score, three levels).
    fn request() -> ProviderRequest {
        ProviderRequest::JevSystemOne(
            serde_json::from_value::<JevRequest>(json!({
                "model": "jev-latest", "state": "s", "questions": {
                    "refund": {"type": "choice", "instructions": "x",
                               "criteria": {"compliant": "a", "violation": "b", "unknown": "c"}},
                    "canonical": {"type": "choice", "instructions": "x",
                                  "criteria": {"passed": "a", "failed": "b", "inconclusive": "c"}},
                    "billing": {"type": "noul", "instructions": "x"},
                    "privacy": {"type": "noul", "instructions": "x"},
                    "compliance": {"type": "score", "instructions": "x",
                                   "criteria": ["low", "mid", "high"]},
                }
            }))
            .expect("request decodes"),
        )
    }

    /// A response holding `answers`.
    fn response(answers: serde_json::Value) -> ProviderResponse {
        let response: JevResponse =
            serde_json::from_value(json!({"model": "jev-1", "answers": answers}))
                .expect("response decodes");
        ProviderResponse::JevSystemOne(response)
    }

    /// Apply `policy` to `answers`.
    fn apply(
        policy: &VerdictTransform,
        answers: serde_json::Value,
    ) -> Result<(Verdict, Value), BlockError> {
        let request = request();
        VerdictTransformer::new(policy, &request).apply(&response(answers))
    }

    /// The outcome `policy` gives `answers`.
    ///
    /// # Panics
    /// Panics when the answer is unusable.
    fn outcome(policy: &VerdictTransform, answers: serde_json::Value) -> VerificationVerdict {
        apply(policy, answers).expect("usable answer").0.outcome
    }

    /// A Choice answer selecting `choice` with confidence 0.6.
    fn choice(key: &str, choice: &str) -> serde_json::Value {
        json!({key: {"type": "choice", "choice": choice, "confidence": 0.6,
                     "probabilities": {choice: 0.6}}})
    }

    /// Canonical labels copy through; a map assigns every custom label its
    /// outcome; confidence never changes the mapping; the answer is the
    /// actual value and the reason names answer and mapping.
    ///
    /// # Panics
    /// Panics when a label maps to another outcome.
    #[test]
    fn choice_maps_labels_and_ignores_confidence() {
        let canonical = VerdictTransform::Choice(ChoiceTransform {
            question: "canonical".into(),
            outcomes: None,
        });
        for (label, expected) in [
            ("passed", VerificationVerdict::Passed),
            ("failed", VerificationVerdict::Failed),
            ("inconclusive", VerificationVerdict::Inconclusive),
        ] {
            assert_eq!(outcome(&canonical, choice("canonical", label)), expected);
        }
        let mapped = VerdictTransform::Choice(ChoiceTransform {
            question: "refund".into(),
            outcomes: Some(BTreeMap::from([
                ("compliant".into(), VerificationVerdict::Passed),
                ("violation".into(), VerificationVerdict::Failed),
                ("unknown".into(), VerificationVerdict::Inconclusive),
            ])),
        });
        let (verdict, actual) = apply(&mapped, choice("refund", "violation")).expect("usable");
        assert_eq!(verdict.outcome, VerificationVerdict::Failed);
        assert_eq!(
            verdict.reason,
            "Question 'refund' selected 'violation' (confidence 0.6), which the policy maps to failed."
        );
        assert!(verdict.citations.is_empty());
        assert_eq!(actual, choice("refund", "violation")["refund"]);
        assert_eq!(
            outcome(&mapped, choice("refund", "unknown")),
            VerificationVerdict::Inconclusive
        );
    }

    /// The probability policy: `q >= pass_at` passes and `q <= fail_at`
    /// fails, both inclusive, values between are inconclusive, and
    /// `expected: false` reads `1 - p`.
    ///
    /// # Panics
    /// Panics when a boundary is judged otherwise.
    #[test]
    fn probability_thresholds_are_inclusive_for_both_polarities() {
        let policy = |expected| {
            VerdictTransform::Probability(ProbabilityTransform {
                question: "billing".into(),
                expected,
                pass_at: 0.75,
                fail_at: 0.25,
            })
        };
        let noul = |p: f64| json!({"billing": {"type": "noul", "noul": p}});
        for (expected, p, judged) in [
            (true, 0.75, VerificationVerdict::Passed),
            (true, 1.0, VerificationVerdict::Passed),
            (true, 0.25, VerificationVerdict::Failed),
            (true, 0.0, VerificationVerdict::Failed),
            (true, 0.5, VerificationVerdict::Inconclusive),
            (true, 0.74, VerificationVerdict::Inconclusive),
            (true, 0.26, VerificationVerdict::Inconclusive),
            (false, 0.25, VerificationVerdict::Passed),
            (false, 0.75, VerificationVerdict::Failed),
            (false, 0.5, VerificationVerdict::Inconclusive),
        ] {
            assert_eq!(
                outcome(&policy(expected), noul(p)),
                judged,
                "{expected} {p}"
            );
        }
        let strict = VerdictTransform::Probability(ProbabilityTransform {
            question: "billing".into(),
            expected: false,
            pass_at: 0.9,
            fail_at: 0.1,
        });
        assert_eq!(outcome(&strict, noul(0.02)), VerificationVerdict::Passed);
        assert_eq!(outcome(&strict, noul(0.98)), VerificationVerdict::Failed);
        let (verdict, actual) = apply(&strict, noul(0.5)).expect("usable");
        assert_eq!(verdict.outcome, VerificationVerdict::Inconclusive);
        assert_eq!(
            verdict.reason,
            "Question 'billing' answered true with probability 0.5; the expected answer false has probability 0.5, between fail_at 0.1 and pass_at 0.9."
        );
        assert_eq!(actual, json!({"type": "noul", "noul": 0.5}));
    }

    /// A Score compares on its level indices, fractional values included.
    ///
    /// # Panics
    /// Panics when a comparison is judged otherwise.
    #[test]
    fn score_compares_level_indices() {
        let policy = |operator, expected| {
            VerdictTransform::Score(ScoreTransform {
                question: "compliance".into(),
                operator,
                expected,
            })
        };
        let score =
            |s: f64| json!({"compliance": {"type": "score", "score": s, "legend": {"0": "low"}}});
        let at_least_two = policy(ComparisonOperator::GreaterThanOrEquals, 2.0);
        assert_eq!(
            outcome(&at_least_two, score(2.0)),
            VerificationVerdict::Passed
        );
        assert_eq!(
            outcome(&at_least_two, score(1.8)),
            VerificationVerdict::Failed
        );
        assert_eq!(
            apply(&at_least_two, score(1.8)).expect("usable").0.reason,
            "Question 'compliance' scored 1.8 on levels 0 to 2; greater_than_or_equals 2 does not hold."
        );
        assert_eq!(
            outcome(&policy(ComparisonOperator::LessThan, 1.0), score(0.0)),
            VerificationVerdict::Passed
        );
        assert_eq!(
            outcome(
                &policy(
                    ComparisonOperator::ApproximatelyEquals { tolerance: 0.25 },
                    1.0
                ),
                score(1.2)
            ),
            VerificationVerdict::Passed
        );
    }

    /// A Score answer's optional confidence and probabilities never change its
    /// comparison when absent or within `0..1`; a present value outside
    /// `0..1` or non-finite makes the answer a check error.
    ///
    /// # Panics
    /// Panics when valid metadata changes the outcome or invalid metadata
    /// yields a verdict.
    #[test]
    fn score_metadata_must_lie_in_the_unit_interval() {
        let at_least_two = VerdictTransform::Score(ScoreTransform {
            question: "compliance".into(),
            operator: ComparisonOperator::GreaterThanOrEquals,
            expected: 2.0,
        });
        let score = |confidence: Option<f64>, probabilities: Option<BTreeMap<String, f64>>| {
            let request = request();
            let response = ProviderResponse::JevSystemOne(JevResponse {
                model: "jev-1".into(),
                answers: BTreeMap::from([(
                    "compliance".into(),
                    JevAnswer::Score {
                        score: 2.0,
                        legend: BTreeMap::from([("2".into(), "high".into())]),
                        confidence,
                        probabilities,
                    },
                )]),
                usage: None,
            });
            VerdictTransformer::new(&at_least_two, &request).apply(&response)
        };
        let levels = |p: f64| Some(BTreeMap::from([("2".to_owned(), p)]));
        for (confidence, probabilities) in
            [(None, None), (Some(0.05), None), (Some(1.0), levels(0.0))]
        {
            assert_eq!(
                score(confidence, probabilities).expect("usable").0.outcome,
                VerificationVerdict::Passed
            );
        }
        for (confidence, probabilities) in [
            (Some(1.5), None),
            (Some(-0.1), None),
            (Some(f64::NAN), None),
            (None, levels(1.5)),
            (Some(0.9), levels(f64::INFINITY)),
        ] {
            let Err(BlockError::Terminal { reason }) = score(confidence, probabilities) else {
                panic!("{confidence:?} must be a check error");
            };
            assert_eq!(
                reason,
                "the answer to question 'compliance' has a confidence or probability outside 0..1"
            );
        }
    }

    /// Missing answers, wrong tags, undeclared or unmapped labels, and
    /// out-of-range or non-finite numbers are check errors.
    ///
    /// # Panics
    /// Panics when an unusable answer yields a verdict.
    #[test]
    fn unusable_answers_are_check_errors() {
        let canonical = VerdictTransform::Choice(ChoiceTransform {
            question: "canonical".into(),
            outcomes: None,
        });
        let billing = VerdictTransform::Probability(ProbabilityTransform {
            question: "billing".into(),
            expected: true,
            pass_at: 0.9,
            fail_at: 0.1,
        });
        let compliance = VerdictTransform::Score(ScoreTransform {
            question: "compliance".into(),
            operator: ComparisonOperator::GreaterThanOrEquals,
            expected: 1.0,
        });
        for (policy, answers) in [
            (&canonical, json!({})),
            (
                &canonical,
                json!({"canonical": {"type": "noul", "noul": 0.5}}),
            ),
            (&canonical, choice("canonical", "maybe")),
            (
                &canonical,
                json!({"canonical": {"type": "choice", "choice": "passed", "confidence": 1.5,
                                     "probabilities": {"passed": 1.5}}}),
            ),
            (&billing, json!({"billing": {"type": "noul", "noul": 1.01}})),
            (
                &billing,
                json!({"billing": {"type": "noul", "noul": -0.01}}),
            ),
            (
                &compliance,
                json!({"compliance": {"type": "score", "score": 2.5, "legend": {}}}),
            ),
            (
                &compliance,
                json!({"compliance": {"type": "score", "score": -1, "legend": {}}}),
            ),
        ] {
            assert!(
                matches!(
                    apply(policy, answers.clone()),
                    Err(BlockError::Terminal { .. })
                ),
                "{answers}"
            );
        }
        let request = request();
        for value in [f64::NAN, f64::INFINITY] {
            let response = ProviderResponse::JevSystemOne(JevResponse {
                model: "jev-1".into(),
                answers: BTreeMap::from([("billing".into(), JevAnswer::Noul { noul: value })]),
                usage: None,
            });
            assert!(matches!(
                VerdictTransformer::new(&billing, &request).apply(&response),
                Err(BlockError::Terminal { .. })
            ));
        }
    }

    /// The Gemini Decisions twin of [`request`]: the same keys, with
    /// Google's own Noul criteria.
    fn google_request() -> ProviderRequest {
        ProviderRequest::GeminiDecisions(
            serde_json::from_value(json!({
                "model": "gemini-decision-1", "input": "s", "questions": {
                    "refund": {"type": "choice", "instructions": "x",
                               "criteria": {"compliant": "a", "violation": "b", "unknown": "c"}},
                    "billing": {"type": "noul", "instructions": "x",
                                "criteria": {"true_description": "t", "false_description": "f"}},
                    "privacy": {"type": "noul", "instructions": "x"},
                    "compliance": {"type": "score", "instructions": "x",
                                   "criteria": ["low", "mid", "high"]},
                }
            }))
            .expect("request decodes"),
        )
    }

    /// Apply `policy` to Google `answers` of [`google_request`].
    fn apply_google(
        policy: &VerdictTransform,
        answers: serde_json::Value,
    ) -> Result<(Verdict, Value), BlockError> {
        let request = google_request();
        let response = ProviderResponse::GeminiDecisions(
            serde_json::from_value(json!({"answers": answers})).expect("response decodes"),
        );
        VerdictTransformer::new(policy, &request).apply(&response)
    }

    /// A Google Noul answer `p`, with Google's confidence.
    fn google_noul(p: f64) -> serde_json::Value {
        json!({"type": "noul", "noul": p, "confidence": 0.7})
    }

    /// Google's own answers feed the same leaf and `all` policies as Jev's:
    /// mapped Choice, both Noul polarities at Google's 0.01 and 0.99 bounds
    /// and the middle, fractional Score, and the aggregate mixtures, where a
    /// failed member dominates an inconclusive one. Google's Noul confidence
    /// stays in the actual value; a Noul outside Google's bounds, a missing
    /// answer, and a Jev answer to a Google request are check errors.
    ///
    /// # Panics
    /// Panics when a Google answer is judged otherwise than the policy says.
    #[test]
    fn google_answers_feed_the_same_policies() {
        let outcome = |policy: &VerdictTransform, answers| {
            apply_google(policy, answers)
                .expect("usable answer")
                .0
                .outcome
        };
        let refund = VerdictTransform::Choice(ChoiceTransform {
            question: "refund".into(),
            outcomes: Some(BTreeMap::from([
                ("compliant".into(), VerificationVerdict::Passed),
                ("violation".into(), VerificationVerdict::Failed),
                ("unknown".into(), VerificationVerdict::Inconclusive),
            ])),
        });
        for (label, expected) in [
            ("compliant", VerificationVerdict::Passed),
            ("violation", VerificationVerdict::Failed),
            ("unknown", VerificationVerdict::Inconclusive),
        ] {
            assert_eq!(outcome(&refund, choice("refund", label)), expected);
        }
        let noul = |expected| {
            VerdictTransform::Probability(ProbabilityTransform {
                question: "billing".into(),
                expected,
                pass_at: 0.9,
                fail_at: 0.1,
            })
        };
        for (expected, p, verdict) in [
            (true, 0.99, VerificationVerdict::Passed),
            (true, 0.01, VerificationVerdict::Failed),
            (true, 0.5, VerificationVerdict::Inconclusive),
            (false, 0.01, VerificationVerdict::Passed),
            (false, 0.99, VerificationVerdict::Failed),
        ] {
            assert_eq!(
                outcome(&noul(expected), json!({"billing": google_noul(p)})),
                verdict,
                "expected {expected}, p {p}"
            );
        }
        let (_, actual) =
            apply_google(&noul(true), json!({"billing": google_noul(0.99)})).expect("usable");
        assert_eq!(actual, google_noul(0.99), "Google's confidence is kept");
        let compliance = VerdictTransform::Score(ScoreTransform {
            question: "compliance".into(),
            operator: ComparisonOperator::GreaterThanOrEquals,
            expected: 1.5,
        });
        let score = |score: f64| {
            json!({"compliance": {"type": "score", "score": score, "confidence": 0.6,
                                  "legend": {"0": "low", "1": "mid", "2": "high"},
                                  "probabilities": {"0": 0.1, "1": 0.3, "2": 0.6}}})
        };
        assert_eq!(
            outcome(&compliance, score(1.5)),
            VerificationVerdict::Passed
        );
        assert_eq!(
            outcome(&compliance, score(1.4)),
            VerificationVerdict::Failed
        );

        let all = VerdictTransform::authored(
            "check.verdict_transform",
            json!({"kind": "all", "transforms": [
                {"kind": "probability", "question": "billing", "expected": false,
                 "pass_at": 0.9, "fail_at": 0.1},
                {"kind": "probability", "question": "privacy", "expected": false,
                 "pass_at": 0.9, "fail_at": 0.1},
            ]}),
        )
        .expect("aggregate holds");
        for (privacy, expected) in [
            (0.03, VerificationVerdict::Passed),
            (0.98, VerificationVerdict::Failed),
            (0.5, VerificationVerdict::Inconclusive),
        ] {
            let answers = json!({"privacy": google_noul(privacy), "billing": google_noul(0.02)});
            assert_eq!(outcome(&all, answers), expected, "0.02/{privacy}");
        }
        let mixed = VerdictTransform::authored(
            "check.verdict_transform",
            json!({"kind": "all", "transforms": [
                {"kind": "probability", "question": "privacy", "expected": false,
                 "pass_at": 0.9, "fail_at": 0.1},
                {"kind": "choice", "question": "refund",
                 "outcomes": {"compliant": "passed", "violation": "failed", "unknown": "inconclusive"}},
            ]}),
        )
        .expect("aggregate holds");
        let mut answers = choice("refund", "unknown");
        answers["privacy"] = google_noul(0.98);
        let (verdict, actual) = apply_google(&mixed, answers).expect("usable");
        assert_eq!(verdict.outcome, VerificationVerdict::Failed);
        assert_eq!(actual["answers"]["privacy"], google_noul(0.98));
        assert_eq!(actual["verdicts"]["refund"]["outcome"], "inconclusive");

        for answers in [
            json!({"billing": google_noul(0.995)}),
            json!({"billing": google_noul(0.005)}),
            json!({"billing": {"type": "noul", "noul": 0.5, "confidence": 1.5}}),
            json!({}),
        ] {
            assert!(
                matches!(
                    apply_google(&noul(true), answers.clone()),
                    Err(BlockError::Terminal { .. })
                ),
                "{answers}"
            );
        }
        let request = google_request();
        assert!(matches!(
            VerdictTransformer::new(&noul(true), &request)
                .apply(&response(json!({"billing": {"type": "noul", "noul": 0.5}}))),
            Err(BlockError::Terminal { .. })
        ));
        for value in [f64::NAN, f64::INFINITY] {
            let response = ProviderResponse::GeminiDecisions(GoogleDecisionsResponse {
                answers: BTreeMap::from([(
                    "billing".into(),
                    GoogleDecisionsAnswer::Noul {
                        noul: value,
                        confidence: 0.9,
                    },
                )]),
                usage: None,
            });
            assert!(
                matches!(
                    VerdictTransformer::new(&noul(true), &request).apply(&response),
                    Err(BlockError::Terminal { .. })
                ),
                "a nonfinite Google Noul {value} is a check error"
            );
        }
    }

    /// The `all` policy over Noul `billing` and `privacy` (expected
    /// false, 0.9/0.1), mapped Choice `refund`, and Score `compliance`
    /// at least 2, its leaves in `order`.
    fn aggregate(order: [usize; 4]) -> VerdictTransform {
        let leaves = [
            json!({"kind": "probability", "question": "billing", "expected": false,
                   "pass_at": 0.9, "fail_at": 0.1}),
            json!({"kind": "probability", "question": "privacy", "expected": false,
                   "pass_at": 0.9, "fail_at": 0.1}),
            json!({"kind": "choice", "question": "refund", "outcomes":
                   {"compliant": "passed", "violation": "failed", "unknown": "inconclusive"}}),
            json!({"kind": "score", "question": "compliance",
                   "operator": "greater_than_or_equals", "expected": 2}),
        ];
        serde_json::from_value(json!({
            "kind": "all",
            "transforms": order.map(|index| leaves[index].clone()),
        }))
        .expect("the aggregate decodes")
    }

    /// Answers to the aggregate's four questions plus an unselected,
    /// unusable `canonical` answer, listed in reverse key order.
    fn answers(billing: f64, privacy: f64, refund: &str, compliance: f64) -> serde_json::Value {
        json!({
            "refund": {"type": "choice", "choice": refund, "confidence": 0.7,
                       "probabilities": {refund: 0.7}},
            "privacy": {"type": "noul", "noul": privacy},
            "compliance": {"type": "score", "score": compliance, "legend": {"2": "high"}},
            "canonical": {"type": "choice", "choice": "maybe", "confidence": 0.5,
                          "probabilities": {"maybe": 0.5}},
            "billing": {"type": "noul", "noul": billing},
        })
    }

    /// Any failed leaf fails, otherwise any inconclusive leaf is
    /// inconclusive, otherwise the aggregate passes, whatever the order of
    /// the leaves or the answers; the unselected answer never counts. The
    /// actual value holds each selected answer and each question's verdict,
    /// and the reason names every question's outcome.
    ///
    /// # Panics
    /// Panics when an outcome, the actual value, or the reason differs.
    #[test]
    fn all_follows_precedence_over_selected_answers() {
        for order in [[0, 1, 2, 3], [3, 2, 1, 0]] {
            let policy = aggregate(order);
            for (privacy, refund, judged) in [
                (0.03, "compliant", VerificationVerdict::Passed),
                (0.98, "compliant", VerificationVerdict::Failed),
                (0.5, "compliant", VerificationVerdict::Inconclusive),
                (0.98, "unknown", VerificationVerdict::Failed),
                (0.03, "unknown", VerificationVerdict::Inconclusive),
            ] {
                assert_eq!(
                    outcome(&policy, answers(0.02, privacy, refund, 2.0)),
                    judged,
                    "{order:?} {privacy} {refund}"
                );
            }
        }
        let (verdict, actual) = apply(
            &aggregate([0, 1, 2, 3]),
            answers(0.02, 0.98, "compliant", 2.0),
        )
        .expect("usable");
        assert!(verdict.citations.is_empty());
        assert_eq!(
            verdict.reason,
            "Selected questions: 'billing' passed, 'privacy' failed, 'refund' passed, 'compliance' passed; all of them must pass, so the check failed."
        );
        let given = answers(0.02, 0.98, "compliant", 2.0);
        assert_eq!(
            actual["answers"],
            json!({"billing": given["billing"], "privacy": given["privacy"],
                   "refund": given["refund"], "compliance": given["compliance"]})
        );
        assert_eq!(
            actual["verdicts"]["privacy"],
            json!({"outcome": "failed", "reason": "Question 'privacy' answered true with probability 0.98; the expected answer false has probability 0.020000000000000018, at most fail_at 0.1."})
        );
        assert_eq!(actual["verdicts"]["billing"]["outcome"], "passed");
        assert_eq!(
            actual["verdicts"]["refund"]["reason"],
            "Question 'refund' selected 'compliant' (confidence 0.7), which the policy maps to passed."
        );
        assert_eq!(
            actual.as_object().map(serde_json::Map::len),
            Some(2),
            "only answers and verdicts: {actual}"
        );
    }

    /// A failed leaf never hides another selected answer that is missing,
    /// mistagged, undeclared, or out of range, in either leaf order.
    ///
    /// # Panics
    /// Panics when an unusable selected answer yields a verdict.
    #[test]
    fn all_validates_every_selected_answer() {
        let mut missing = answers(0.02, 0.98, "compliant", 2.0);
        missing
            .as_object_mut()
            .map(|object| object.remove("compliance"));
        let mut mistagged = answers(0.02, 0.98, "compliant", 2.0);
        mistagged["billing"] = json!({"type": "score", "score": 1, "legend": {}});
        for (unusable, reason) in [
            (
                missing,
                "the decision response has no answer to question 'compliance'",
            ),
            (
                mistagged,
                "the answer to question 'billing' is not the noul answer its policy reads",
            ),
            (
                answers(0.02, 0.98, "refunded", 2.0),
                "the answer to question 'refund' selected an option the question does not declare",
            ),
            (
                answers(0.02, 0.98, "compliant", 2.5),
                "the answer to question 'compliance' has a score outside its levels 0 to 2",
            ),
            (
                answers(1.5, 0.98, "compliant", 2.0),
                "the answer to question 'billing' has a probability outside 0..1",
            ),
        ] {
            for order in [[1, 0, 2, 3], [3, 2, 0, 1]] {
                let Err(BlockError::Terminal { reason: refused }) =
                    apply(&aggregate(order), unusable.clone())
                else {
                    panic!("{order:?} {unusable} must be a check error");
                };
                assert_eq!(refused, reason, "{order:?}");
            }
        }
    }
}
