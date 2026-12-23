//! Versioned rules and flat, ordered sets of rules.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::envelope::CardKind;
use crate::envelope::Spec;
use crate::error::WyrdError;
use crate::reference::{CardRef, Ref};

/// Maximum number of selection entries and expanded rule occurrences.
pub const MAX_REQUIREMENT_SELECTION: usize = 1_000;

/// Ordered selections for a requirement manifest.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RequirementSelection {
    /// Exact sets to expand first.
    #[serde(default)]
    pub requirement_sets: Vec<CardRef>,
    /// Exact rules to select after the sets.
    #[serde(default)]
    pub requirements: Vec<CardRef>,
}

/// Version one of the resolved requirement manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RequirementManifest {
    /// Manifest wire version, currently one.
    #[schemars(range(min = 1, max = 1))]
    #[cfg_attr(feature = "server", schema(minimum = 1, maximum = 1))]
    pub schema_version: u32,
    /// Resolved sets, in first selection order.
    pub requirement_sets: Vec<CardRef>,
    /// Resolved rules, in first occurrence order.
    pub requirements: Vec<ResolvedRequirement>,
}

/// One resolved rule and the ways it was selected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ResolvedRequirement {
    /// Exact server-resolved rule identity.
    #[serde(rename = "ref")]
    pub reference: CardRef,
    /// Statement read from the rule, never from the request.
    pub statement: String,
    /// Optional rule title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Every distinct selected set containing the rule.
    pub set_refs: Vec<CardRef>,
    /// Whether the rule was selected directly as well.
    pub direct: bool,
}

/// Resolve a complete selection using an authorized, tenant-scoped lookup.
///
/// The lookup must return only active, readable Cards. Every supplied UID is
/// checked before deduplication, including repeated references. No partial
/// manifest is returned when any lookup fails.
///
/// # Errors
/// Returns a validation error for an unavailable pin, wrong kind, or conflicting
/// versions of the same kind and name.
pub fn resolve_requirements(
    selection: &RequirementSelection,
    mut lookup: impl FnMut(&CardRef) -> Option<(CardRef, Spec)>,
) -> Result<RequirementManifest, WyrdError> {
    let mut count = selection.requirement_sets.len() + selection.requirements.len();
    if count > MAX_REQUIREMENT_SELECTION {
        return Err(invalid("selection", "too many selected references"));
    }
    let mut versions = HashMap::new();
    let mut rule_positions = HashMap::new();
    let mut seen_sets = HashSet::new();
    let mut manifest = RequirementManifest {
        schema_version: 1,
        requirement_sets: Vec::new(),
        requirements: Vec::new(),
    };
    let mut resolve = |reference: &CardRef, kind: CardKind| {
        if reference.kind != kind {
            return Err(invalid("selection", "unexpected card kind"));
        }
        let (resolved, spec) = lookup(reference).ok_or_else(unavailable)?;
        if !reference.same_identity(&resolved)
            || resolved.uid.is_none()
            || reference
                .uid
                .as_ref()
                .is_some_and(|uid| Some(uid) != resolved.uid.as_ref())
        {
            return Err(unavailable());
        }
        let key = (resolved.kind.clone(), resolved.name.clone());
        if versions
            .insert(key, resolved.version.clone())
            .is_some_and(|old| old != resolved.version)
        {
            return Err(invalid("selection", "conflicting versions"));
        }
        Ok((resolved, spec))
    };
    for set in &selection.requirement_sets {
        let (set_ref, spec) = resolve(set, CardKind::RequirementSet)?;
        let Spec::RequirementSet(set_spec) = spec else {
            return Err(unavailable());
        };
        set_spec.validate()?;
        count = count.saturating_add(set_spec.members.len());
        if count > MAX_REQUIREMENT_SELECTION {
            return Err(invalid("selection", "too many expanded references"));
        }
        if seen_sets.insert((set_ref.identity_key(), set_ref.uid.clone())) {
            manifest.requirement_sets.push(set_ref.clone());
        }
        for member in set_spec.members {
            let reference = member.as_card_ref().ok_or_else(unavailable)?;
            let (rule_ref, spec) = resolve(reference, CardKind::Requirement)?;
            let Spec::Requirement(rule) = spec else {
                return Err(unavailable());
            };
            rule.validate()?;
            add_rule(
                &mut manifest.requirements,
                &mut rule_positions,
                rule_ref,
                rule,
                Some(&set_ref),
            );
        }
    }
    for reference in &selection.requirements {
        let (rule_ref, spec) = resolve(reference, CardKind::Requirement)?;
        let Spec::Requirement(rule) = spec else {
            return Err(unavailable());
        };
        rule.validate()?;
        add_rule(
            &mut manifest.requirements,
            &mut rule_positions,
            rule_ref,
            rule,
            None,
        );
    }
    Ok(manifest)
}

/// Add one resolved rule while retaining all distinct selection sources.
fn add_rule(
    rules: &mut Vec<ResolvedRequirement>,
    positions: &mut HashMap<
        (
            crate::reference::CardRefIdentity,
            Option<crate::ids::CardUid>,
        ),
        usize,
    >,
    reference: CardRef,
    rule: RequirementSpec,
    set: Option<&CardRef>,
) {
    let key = (reference.identity_key(), reference.uid.clone());
    if let Some(&position) = positions.get(&key) {
        let existing = &mut rules[position];
        if let Some(set) = set {
            if !existing.set_refs.contains(set) {
                existing.set_refs.push(set.clone());
            }
        } else {
            existing.direct = true;
        }
    } else {
        positions.insert(key, rules.len());
        rules.push(ResolvedRequirement {
            reference,
            statement: rule.statement,
            title: rule.title,
            set_refs: set.into_iter().cloned().collect(),
            direct: set.is_none(),
        });
    }
}

/// A non-disclosing refusal for an unavailable or mismatched reference.
fn unavailable() -> WyrdError {
    invalid("selection", "a requested dependency is unavailable")
}

/// A rule independent of its evaluator or execution policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RequirementSpec {
    /// Optional display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The proposition that must hold.
    pub statement: String,
    /// Optional longer explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional classification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

impl RequirementSpec {
    /// Check that the rule has a nonblank statement.
    ///
    /// # Errors
    /// Returns a validation error for a blank statement.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if self.statement.trim().is_empty() {
            return Err(invalid("statement", "statement must not be blank"));
        }
        Ok(())
    }
}

/// A nonempty ordered selection of exact Requirement Cards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RequirementSetSpec {
    /// References to rules, in the order they should be selected.
    pub members: Vec<Ref>,
}

impl RequirementSetSpec {
    /// Validate the authored members before resolving them.
    ///
    /// # Errors
    /// Returns a validation error for an empty set, a non-rule member or
    /// conflicting versions of the same rule.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if self.members.is_empty() {
            return Err(invalid("members", "a requirement set must have members"));
        }
        if self.members.len() > MAX_REQUIREMENT_SELECTION {
            return Err(invalid("members", "too many members"));
        }
        let mut versions = HashMap::new();
        for (index, member) in self.members.iter().enumerate() {
            let Some(target) = member.target() else {
                return Err(invalid(&format!("members[{index}]"), "unresolved member"));
            };
            if target.kind != CardKind::Requirement {
                return Err(invalid(
                    &format!("members[{index}]"),
                    "member must be a Requirement",
                ));
            }
            if let Some(version) = target.version
                && versions
                    .insert(target.name, version.clone())
                    .is_some_and(|prior| prior != version)
            {
                return Err(invalid(
                    &format!("members[{index}]"),
                    "conflicting rule versions",
                ));
            }
        }
        Ok(())
    }

    /// Remove repeated exact members after their server UIDs have been bound.
    ///
    /// # Errors
    /// Returns a validation error for invalid or inconsistent pins.
    pub fn normalize(&mut self) -> Result<(), WyrdError> {
        self.validate()?;
        let mut seen: Vec<CardRef> = Vec::new();
        let mut members = Vec::new();
        for member in &self.members {
            let Some(reference) = member.as_card_ref().filter(|r| r.uid.is_some()) else {
                return Err(invalid("members", "members must have resolved UIDs"));
            };
            if let Some(prior) = seen.iter().find(|r| r.same_identity(reference)) {
                if prior.uid != reference.uid {
                    return Err(invalid("members", "conflicting rule UIDs"));
                }
            } else {
                seen.push(reference.clone());
                members.push(member.clone());
            }
        }
        self.members = members;
        Ok(())
    }
}

/// A structured refusal for a rule or set field.
fn invalid(path: &str, message: &str) -> WyrdError {
    WyrdError::Validation {
        message: format!("{path}: {message}"),
        details: json!({"rule": "requirement", "path": path}),
    }
}

#[cfg(test)]
mod tests {
    //! Selection order, pin validation and set constraints.

    use super::*;

    /// Build an exact reference with a distinct, valid version 7 UID.
    fn reference(kind: &str, name: &str, version: &str, suffix: u8) -> CardRef {
        serde_json::from_value(json!({
            "kind": kind, "name": name, "version": version,
            "uid": format!("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b{suffix:02x}")
        }))
        .expect("valid fixture reference")
    }

    /// Resolve two overlapping sets and a direct selection without losing sources.
    #[test]
    fn selection_keeps_order_and_all_sources() {
        let rule = reference("Requirement", "leakage", "1.0.0", 1);
        let other = reference("Requirement", "accuracy", "1.0.0", 2);
        let first = reference("RequirementSet", "first-set", "1.0.0", 3);
        let second = reference("RequirementSet", "second-set", "1.0.0", 4);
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
                other.clone(),
                Spec::Requirement(RequirementSpec {
                    title: Some("Accuracy".into()),
                    statement: "Accurate".into(),
                    description: None,
                    category: None,
                }),
            ),
            (
                first.clone(),
                Spec::RequirementSet(RequirementSetSpec {
                    members: vec![
                        Ref::Ref(rule.clone()),
                        Ref::Ref(other.clone()),
                        Ref::Ref(rule.clone()),
                    ],
                }),
            ),
            (
                second.clone(),
                Spec::RequirementSet(RequirementSetSpec {
                    members: vec![Ref::Ref(rule.clone())],
                }),
            ),
        ];
        let selection = RequirementSelection {
            requirement_sets: vec![first.clone(), second.clone(), first.clone()],
            requirements: vec![rule.clone()],
        };
        let manifest = resolve_requirements(&selection, |r| {
            entries
                .iter()
                .find(|(key, _)| key.same_identity(r))
                .cloned()
        })
        .expect("valid selection");
        assert_eq!(
            manifest.requirement_sets,
            vec![first.clone(), second.clone()]
        );
        assert_eq!(manifest.requirements.len(), 2);
        assert_eq!(manifest.requirements[0].reference, rule);
        assert_eq!(
            manifest.requirements[0].set_refs,
            vec![first.clone(), second]
        );
        assert!(manifest.requirements[0].direct);
        assert_eq!(manifest.requirements[1].reference, other);
        assert_eq!(manifest.requirements[1].set_refs, vec![first]);
        assert!(!manifest.requirements[1].direct);
        assert!(
            resolve_requirements(&RequirementSelection::default(), |_| None)
                .expect("empty selection")
                .requirements
                .is_empty()
        );
    }

    /// Check repeated pins before deduplication and reject conflicting versions.
    #[test]
    fn rejects_stale_pins_and_conflicting_versions() {
        let rule = reference("Requirement", "leakage", "1.0.0", 1);
        let stale = reference("Requirement", "leakage", "1.0.0", 2);
        let newer = reference("Requirement", "leakage", "2.0.0", 3);
        let spec = Spec::Requirement(RequirementSpec {
            title: None,
            statement: "No leakage".into(),
            description: None,
            category: None,
        });
        let lookup = |r: &CardRef| {
            Some((
                if r.version == rule.version {
                    rule.clone()
                } else {
                    newer.clone()
                },
                spec.clone(),
            ))
        };
        assert!(
            resolve_requirements(
                &RequirementSelection {
                    requirements: vec![rule.clone(), stale],
                    ..Default::default()
                },
                lookup
            )
            .is_err()
        );
        assert!(
            resolve_requirements(
                &RequirementSelection {
                    requirements: vec![rule.clone(), newer.clone()],
                    ..Default::default()
                },
                lookup
            )
            .is_err()
        );
    }

    /// Reject nested sets and blank rules; normalize duplicates in authored order.
    #[test]
    fn validates_and_normalizes_sets() {
        let rule = reference("Requirement", "leakage", "1.0.0", 1);
        let set = reference("RequirementSet", "first-set", "1.0.0", 2);
        let mut members = RequirementSetSpec {
            members: vec![Ref::Ref(rule.clone()), Ref::Ref(rule)],
        };
        members.normalize().expect("valid set");
        assert_eq!(members.members.len(), 1);
        assert!(RequirementSetSpec { members: vec![] }.validate().is_err());
        assert!(
            RequirementSetSpec {
                members: vec![Ref::Ref(set)]
            }
            .validate()
            .is_err()
        );
        assert!(
            RequirementSpec {
                title: None,
                statement: "  ".into(),
                description: None,
                category: None
            }
            .validate()
            .is_err()
        );
    }
}
