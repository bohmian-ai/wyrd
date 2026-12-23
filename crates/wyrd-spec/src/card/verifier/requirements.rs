//! Compile registered rules into the native requirement occurrences.

use super::{Requirement, RequirementBindings, VerifierSpec};
use crate::card::requirement::{RequirementSelection, ResolvedRequirement, resolve_requirements};
use crate::envelope::Spec;
use crate::error::WyrdError;
use crate::reference::{CardRef, Ref};
use crate::verification::TaskId;
use std::collections::{HashMap, HashSet};

/// Maximum number of declared checks after expanding a Verifier.
pub const MAX_REQUIREMENT_CHECKS: usize = 1_000;

/// Provenance for one compiled occurrence, before runtime fanout.
#[derive(Debug, Clone, PartialEq)]
pub struct RequirementLineage {
    /// Step owning the check, or `None` for a whole-Verifier check.
    pub step: Option<TaskId>,
    /// Verifier-unique check ID.
    pub id: TaskId,
    /// The exact rule and all of its selection sources.
    pub rule: ResolvedRequirement,
}

/// Runtime occurrences and their provenance. The registered spec stays unchanged.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledRequirements {
    /// A Verifier with its selected rules compiled to ordinary occurrences.
    pub spec: VerifierSpec,
    /// Provenance for each registered rule occurrence, in execution order.
    pub lineage: Vec<RequirementLineage>,
}

impl VerifierSpec {
    /// Whether this Verifier needs a registry lookup to compile its rules.
    #[must_use]
    pub fn has_requirement_references(&self) -> bool {
        self.steps.iter().any(|step| {
            step.requirement_bindings.is_some()
                || step.requirements.iter().any(|r| r.requirement.is_some())
        }) || self.requirement_bindings.is_some()
            || self.requirements.iter().any(|r| r.requirement.is_some())
    }

    /// Compile pinned rules and bindings with an authorized registry lookup.
    ///
    /// The lookup must return the current active, readable Card and its exact
    /// UID. The compiled copy is for validation and execution only; persist the
    /// original references instead. Validate the returned spec with the usual
    /// Verifier validator before executing it.
    ///
    /// # Errors
    /// Returns a validation error for an unavailable or conflicting pin, a
    /// check of an unselected rule, or an excessive expansion.
    pub fn compile_requirements(
        &self,
        mut lookup: impl FnMut(&CardRef) -> Option<(CardRef, Spec)>,
    ) -> Result<CompiledRequirements, WyrdError> {
        let mut compiled = self.clone();
        let mut all = RequirementSelection::default();
        for (requirements, bindings) in self
            .steps
            .iter()
            .map(|step| (&step.requirements, step.requirement_bindings.as_ref()))
            .chain(std::iter::once((
                &self.requirements,
                self.requirement_bindings.as_ref(),
            )))
        {
            for requirement in requirements {
                if let Some(reference) = &requirement.requirement {
                    all.requirements.push(exact(reference)?);
                }
            }
            if let Some(bindings) = bindings {
                all.requirement_sets.extend(
                    bindings
                        .requirement_sets
                        .iter()
                        .map(exact)
                        .collect::<Result<Vec<_>, _>>()?,
                );
                all.requirements
                    .extend(
                        bindings
                            .requirements
                            .iter()
                            .map(exact)
                            .collect::<Result<Vec<_>, _>>()?,
                    );
                // Check pins participate in the same version conflict check.
                all.requirements.extend(
                    bindings
                        .checks
                        .iter()
                        .map(|check| exact(&check.requirement))
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
        }
        resolve_requirements(&all, &mut lookup)?;
        let mut lineage = Vec::new();
        for step in &mut compiled.steps {
            compile_scope(
                &mut step.requirements,
                step.requirement_bindings.take().as_ref(),
                Some(&step.id),
                &mut lookup,
                &mut lineage,
            )?;
        }
        compile_scope(
            &mut compiled.requirements,
            compiled.requirement_bindings.take().as_ref(),
            None,
            &mut lookup,
            &mut lineage,
        )?;
        let count = compiled.all_requirements().count();
        if count > MAX_REQUIREMENT_CHECKS {
            return Err(invalid("requirements", "too many expanded checks"));
        }
        Ok(CompiledRequirements {
            spec: compiled,
            lineage,
        })
    }
}

/// Compile one scope, retaining distinct IDs even when they judge the same rule.
fn compile_scope(
    requirements: &mut Vec<Requirement>,
    bindings: Option<&RequirementBindings>,
    step: Option<&TaskId>,
    lookup: &mut impl FnMut(&CardRef) -> Option<(CardRef, Spec)>,
    lineage: &mut Vec<RequirementLineage>,
) -> Result<(), WyrdError> {
    for requirement in requirements.iter_mut() {
        if let Some(reference) = requirement.requirement.take() {
            let manifest = resolve_requirements(
                &RequirementSelection {
                    requirements: vec![exact(&reference)?],
                    ..Default::default()
                },
                &mut *lookup,
            )?;
            let rule = manifest
                .requirements
                .into_iter()
                .next()
                .ok_or_else(|| invalid("requirement", "unavailable rule"))?;
            requirement.statement.clone_from(&rule.statement);
            // Keep the pin on the in-memory occurrence so result capture can
            // avoid copying the rule's statement into public execution records.
            requirement.requirement = Some(reference);
            lineage.push(RequirementLineage {
                step: step.cloned(),
                id: requirement.id.clone(),
                rule,
            });
        }
    }
    if let Some(bindings) = bindings {
        let selection = RequirementSelection {
            requirement_sets: bindings
                .requirement_sets
                .iter()
                .map(exact)
                .collect::<Result<_, _>>()?,
            requirements: bindings
                .requirements
                .iter()
                .map(exact)
                .collect::<Result<_, _>>()?,
        };
        let manifest = resolve_requirements(&selection, &mut *lookup)?;
        let selected_by_identity = manifest
            .requirements
            .iter()
            .map(|rule| (rule.reference.identity_key(), rule))
            .collect::<HashMap<_, _>>();
        let mut checked_rules = HashSet::new();
        for check in &bindings.checks {
            let reference = exact(&check.requirement)?;
            // The outer resolution validates every supplied pin. Match the
            // full exact pin against the authorized selection here.
            let selected = selected_by_identity
                .get(&reference.identity_key())
                .copied()
                .filter(|rule| reference.uid.is_none() || rule.reference.uid == reference.uid)
                .ok_or_else(|| invalid("checks", "check must name a selected rule"))?;
            checked_rules.insert(selected.reference.identity_key());
            requirements.push(Requirement {
                id: check.id.clone(),
                statement: selected.statement.clone(),
                requirement: Some(Ref::Ref(selected.reference.clone())),
                check: check.check.clone(),
            });
            lineage.push(RequirementLineage {
                step: step.cloned(),
                id: check.id.clone(),
                rule: selected.clone(),
            });
        }
        if manifest
            .requirements
            .iter()
            .any(|rule| !checked_rules.contains(&rule.reference.identity_key()))
        {
            return Err(invalid("checks", "each selected rule needs a check"));
        }
    }
    Ok(())
}

/// Require a durable exact reference before resolving a rule.
fn exact(reference: &Ref) -> Result<CardRef, WyrdError> {
    reference
        .as_card_ref()
        .cloned()
        .ok_or_else(|| invalid("requirement", "unresolved reference"))
}

/// A non-disclosing compilation refusal.
fn invalid(path: &str, message: &str) -> WyrdError {
    WyrdError::Validation {
        message: format!("{path}: {message}"),
        details: serde_json::json!({"rule": "requirement", "path": path}),
    }
}

#[cfg(test)]
mod tests {
    //! Compilation of registered rule selections into native checks.

    use serde_json::json;

    use super::*;

    /// Stored-spec consumers visit mapped checks once at both scopes.
    #[test]
    fn mapped_checks_are_visible_to_native_consumers() {
        let rule = reference("Requirement", "mapped-rule", 1);
        let agent =
            json!({"kind":"agent", "agent":{"kind":"Agent", "name":"judge", "version":"1.0.0"}});
        let drift = json!({"kind":"drift", "on":"inputs.samples", "method":"Spc",
            "signal":{"kind":"Metric", "name":"x"}, "condition":{"kind":"Statistical"}});
        let spec: VerifierSpec = serde_json::from_value(json!({
            "inputs":{"samples":{"type":"samples", "features":["x"]}},
            "steps":[{"id":"step", "action":{"kind":"code", "entrypoint":"run",
                "source":{"inline":"def run():\n    return 1\n"}},
                "requirement_bindings":{"requirements":[rule], "checks":[
                    {"id":"step-agent", "requirement":rule, "check":agent}]}}],
            "requirement_bindings":{"requirements":[rule], "checks":[
                {"id":"whole-agent", "requirement":rule, "check":agent},
                {"id":"whole-drift", "requirement":rule, "check":drift}]}
        }))
        .expect("verifier");
        assert_eq!(
            spec.declared_checks()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["step-agent", "whole-agent", "whole-drift"]
        );
        assert_eq!(spec.agent_calls().len(), 2);
        assert_eq!(
            spec.drift_checks()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["whole-drift"]
        );
    }
    use crate::card::requirement::{RequirementSetSpec, RequirementSpec};

    /// Parse one fixed exact reference for these fixtures.
    fn reference(kind: &str, name: &str, suffix: u16) -> CardRef {
        serde_json::from_value(json!({"kind": kind, "name": name, "version": "1.0.0",
            "uid": format!("01890f28-7c4a-7cc3-98e7-4f4a3c2d{suffix:04x}")}))
        .expect("valid reference")
    }

    /// Two sets and a direct selection produce one rule with two distinct checks.
    #[test]
    fn compiles_in_order_and_preserves_sources() {
        let rule = reference("Requirement", "leakage", 1);
        let first = reference("RequirementSet", "first-set", 2);
        let second = reference("RequirementSet", "second-set", 3);
        let check = json!({"kind": "assert", "path": "inputs.code", "operator": "is_not_null"});
        let body = json!({
            "inputs": {"code": {"type": "json"}},
            "requirements": [{"id": "inline", "statement": "Existing rule", "check": check}],
            "requirement_bindings": {"requirement_sets": [first, second], "requirements": [rule],
                "checks": [{"id": "first-check", "requirement": rule, "check": check},
                           {"id": "second-check", "requirement": rule, "check": check}]}
        });
        let verifier: VerifierSpec = serde_json::from_value(body.clone()).expect("valid verifier");
        let entries = [
            (
                rule.clone(),
                Spec::Requirement(RequirementSpec {
                    title: None,
                    statement: "No leakage".into(),
                    description: None,
                    category: None,
                }),
            ),
            (
                first.clone(),
                Spec::RequirementSet(RequirementSetSpec {
                    members: vec![Ref::Ref(rule.clone())],
                }),
            ),
            (
                second.clone(),
                Spec::RequirementSet(RequirementSetSpec {
                    members: vec![Ref::Ref(rule.clone())],
                }),
            ),
        ];
        let compiled = verifier
            .compile_requirements(|r| {
                entries
                    .iter()
                    .find(|(key, _)| key.same_identity(r))
                    .cloned()
            })
            .expect("valid compilation");
        compiled.spec.validate().expect("valid compiled verifier");
        assert_eq!(
            compiled
                .spec
                .requirements
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            ["inline", "first-check", "second-check"]
        );
        assert_eq!(compiled.spec.requirements[1].statement, "No leakage");
        assert_eq!(compiled.lineage.len(), 2);
        assert_eq!(compiled.lineage[0].rule.set_refs, vec![first, second]);
        assert!(compiled.lineage[0].rule.direct);
        let encoded = serde_json::to_value(&verifier).expect("serializable");
        assert_eq!(
            serde_json::from_value::<VerifierSpec>(encoded).expect("round trip"),
            verifier
        );
        let mut missing = verifier.clone();
        missing
            .requirement_bindings
            .as_mut()
            .expect("bindings")
            .checks
            .clear();
        assert!(
            missing
                .compile_requirements(|r| entries
                    .iter()
                    .find(|(key, _)| key.same_identity(r))
                    .cloned())
                .is_err()
        );
    }

    /// Mapping order is independent of selection order even at the aggregate limit.
    #[test]
    fn reversed_bindings_preserve_each_exact_pin_at_the_limit() {
        let rules = (1..=500)
            .map(|i| reference("Requirement", &format!("rule-{i}"), i))
            .collect::<Vec<_>>();
        let checks = rules
            .iter()
            .rev()
            .map(|rule| {
                json!({
                    "id":rule.name, "requirement":rule,
                    "check":{"kind":"assert","path":"inputs.code","operator":"is_not_null"}
                })
            })
            .collect::<Vec<_>>();
        let mut verifier: VerifierSpec = serde_json::from_value(json!({
            "inputs":{"code":{"type":"json"}},
            "requirement_bindings":{"requirements":rules,"checks":checks}
        }))
        .expect("valid bindings");
        let entries = rules
            .iter()
            .map(|rule| {
                (
                    rule.identity_key(),
                    (
                        rule.clone(),
                        Spec::Requirement(RequirementSpec {
                            statement: rule.name.to_string(),
                            title: None,
                            description: None,
                            category: None,
                        }),
                    ),
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        let lookup = |pin: &CardRef| entries.get(&pin.identity_key()).cloned();
        let compiled = verifier
            .compile_requirements(lookup)
            .expect("1,000 references");
        assert_eq!(compiled.lineage.len(), rules.len());
        assert_eq!(compiled.spec.requirements.len(), rules.len());
        for (i, rule) in rules.iter().rev().enumerate() {
            assert_eq!(&compiled.lineage[i].rule.reference, rule);
            assert_eq!(
                compiled.spec.requirements[i].id.as_str(),
                rule.name.as_str()
            );
            assert_eq!(compiled.spec.requirements[i].statement, rule.name.as_str());
        }
        let mut stale = rules[0].clone();
        stale.uid = rules[1].uid.clone();
        verifier
            .requirement_bindings
            .as_mut()
            .expect("bindings")
            .checks[499]
            .requirement = Ref::Ref(stale);
        assert!(verifier.compile_requirements(lookup).is_err());
    }

    /// Selecting either claim form must preserve errors from the nested check.
    #[test]
    fn nested_check_diagnostic_survives_claim_selection() {
        let rule = reference("Requirement", "leakage", 1);
        for mut body in [
            json!({"statement":"No leakage"}),
            json!({"requirement":rule}),
        ] {
            body["id"] = json!("judge");
            body["check"] = json!({
                "kind":"code", "entrypoint":"check", "inputs":{"answer":"inputs.answer"},
                "source":{"inline":"def check(answer):\n    return answer\n"},
                "response_format":"verdict"
            });
            serde_json::from_value::<Requirement>(body.clone()).expect("valid code check");
            body["check"]["response_format"] = json!({"kind":"verdict", "unexpected_option":true});
            let error = serde_json::from_value::<Requirement>(body).expect_err("unknown option");
            assert!(error.to_string().contains("unexpected_option"), "{error}");
        }
    }

    /// Inline and referenced forms are exclusive and retain their wire shape.
    #[test]
    fn occurrence_requires_exactly_one_claim_form() {
        let check = json!({"kind": "assert", "path": "inputs.code", "operator": "is_not_null"});
        let rule = reference("Requirement", "leakage", 1);
        let inline = json!({"id": "judge", "statement": "No leakage", "check": check});
        let linked = json!({"id": "judge", "requirement": rule, "check": check});
        for body in [&inline, &linked] {
            let parsed: Requirement =
                serde_json::from_value(body.clone()).expect("valid occurrence");
            assert_eq!(serde_json::to_value(parsed).expect("serializable"), *body);
            for field in ["statement", "requirement"] {
                let mut invalid = body.clone();
                invalid[field] = json!(null);
                assert!(serde_json::from_value::<Requirement>(invalid).is_err());
            }
        }
        assert!(
            serde_json::from_value::<Requirement>(json!({"id": "judge", "check": check})).is_err()
        );
        assert!(
            serde_json::from_value::<Requirement>(
                json!({"id": "judge", "statement": "x", "requirement": rule, "check": check})
            )
            .is_err()
        );
    }
}
