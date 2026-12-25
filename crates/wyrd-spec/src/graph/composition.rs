//! Service-root composition rules for composite Card submissions.

use std::collections::{BTreeSet, HashSet};

use super::{GraphError, GraphSubmission, RootPick, identity_key, submission_card_ref};
use crate::card::agent::AgentSpec;
use crate::card::operator::Reaction;
use crate::card::service::ServiceComponent;
use crate::card::verifier::{OWNER_OCCURRENCE_KEY, VerificationBinding};
use crate::envelope::{CardKind, Spec};
use crate::error::WyrdError;
use crate::reference::InlineableRef;

/// Validate peer ownership and verification binding links in a submission graph.
///
/// Service components represent runtime-owned dependencies. A Verifier is a
/// peer Card and cannot appear in `Service.spec.components`. When the
/// selected root is a Service, every
/// Verifier submitted in the same bundle must also be the target of a
/// `verified_by` binding on the Service, one of its components, or a submitted
/// standalone Agent. Standalone peer-card submissions are intentionally
/// unaffected.
///
/// # Errors
/// Returns [`GraphError::InvalidSpec`] when a submitted spec cannot be decoded
/// or a Service repeats a component alias or uses the reserved
/// [`OWNER_OCCURRENCE_KEY`] as one (the alias keys a component's verification
/// bindings, so it must be unique within its Service and distinct from the
/// owner's own occurrence),
/// [`GraphError::InvalidServiceComponentKind`] when a Service owns a peer-only
/// card, or [`GraphError::UnboundVerifierPeer`] when a Service-root bundle
/// includes a Verifier no local subject binds.
pub fn validate_composition(
    submissions: &[GraphSubmission],
    root: &RootPick,
) -> Result<(), GraphError> {
    for GraphSubmission {
        submission, spec, ..
    } in submissions
    {
        let Spec::Service(service) = spec else {
            continue;
        };
        let service_ref = submission_card_ref(submission).ok_or(GraphError::Empty)?;
        let mut aliases = BTreeSet::new();
        for (index, component) in service.components.iter().enumerate() {
            if component.alias == OWNER_OCCURRENCE_KEY {
                return Err(GraphError::InvalidSpec {
                    message: format!(
                        "spec.components[{index}].alias {OWNER_OCCURRENCE_KEY:?} is reserved for the Service's own bindings"
                    ),
                });
            }
            if !aliases.insert(component.alias.as_str()) {
                return Err(GraphError::InvalidSpec {
                    message: format!(
                        "spec.components[{index}].alias {:?} repeats an earlier component alias",
                        component.alias
                    ),
                });
            }
            let Some(component_ref) = component.card_ref.target() else {
                continue;
            };
            if component_ref.kind == CardKind::Verifier {
                return Err(GraphError::InvalidServiceComponentKind {
                    service: Box::new(service_ref),
                    alias: component.alias.clone(),
                    component: Box::new(component_ref),
                    field: format!("spec.components[{index}].ref"),
                });
            }
        }
    }

    if root.root.kind != CardKind::Service {
        return Ok(());
    }

    let bound = submissions
        .iter()
        .flat_map(|graph| graph.spec.binding_sites())
        .filter(|site| !site.nested)
        .flat_map(|site| site.bindings)
        .filter_map(|binding| binding.verifier.target())
        .filter_map(|verifier| verifier.identity_key())
        .collect::<BTreeSet<_>>();

    for GraphSubmission { submission, .. } in submissions {
        if submission.kind != CardKind::Verifier {
            continue;
        }
        let peer = submission_card_ref(submission).ok_or(GraphError::Empty)?;
        if !bound.contains(&identity_key(&peer)) {
            return Err(GraphError::UnboundVerifierPeer {
                root: Box::new(root.root.clone()),
                peer: Box::new(peer),
            });
        }
    }

    Ok(())
}

/// Return every stable validation error for one `verified_by` list.
///
/// Verification bindings are part of the shared Card contract, so loaders and
/// server registration use this pure projection rather than maintaining
/// independent kind and duplicate checks. An unresolved Verifier path is
/// left to its owning boundary.
///
/// The checks are: the Verifier reference names a `Verifier` Card; one subject
/// occurrence binds each Verifier version at most once; and one
/// `on_failure` or `on_verdict_change` list names each workspace destination,
/// or carries each identical HTTP request, at most once.
///
/// Duplicate Verifiers are found by canonical named identity
/// ([`crate::reference::CardRef::identity_key`]), so the optional
/// server-managed `uid` cannot make one exact version look distinct.
#[must_use]
pub fn binding_validation_errors(bindings: &[VerificationBinding], field: &str) -> Vec<WyrdError> {
    let mut seen_verifiers = HashSet::new();
    let mut errors = Vec::new();
    for (index, binding) in bindings.iter().enumerate() {
        let binding_field = format!("{field}[{index}]");
        if let Some(verifier) = binding.verifier.target() {
            if verifier.kind != CardKind::Verifier {
                errors.push(WyrdError::SpecInvalidVerifierRefKind {
                    message: format!(
                        "{binding_field}.verifier {} has kind {}",
                        verifier.name,
                        verifier.kind.wire_name()
                    ),
                    details: serde_json::json!({
                        "field": format!("{binding_field}.verifier"),
                        "target": verifier,
                        "expected_kind": "Verifier"
                    }),
                });
            }
            if !seen_verifiers.insert(verifier.clone()) {
                errors.push(WyrdError::SpecDuplicateVerificationBinding {
                    message: format!("duplicate {field} Verifier {verifier}"),
                    details: serde_json::json!({ "field": binding_field, "verifier": verifier }),
                });
            }
        }
        for (list, reactions) in binding.reaction_lists() {
            check_reactions(reactions, &format!("{binding_field}.{list}"), &mut errors);
        }
    }
    errors
}

/// Push an error for each reaction repeated in one list at `list_field`, such
/// as `verified_by[0].on_failure`.
fn check_reactions(reactions: &[Reaction], list_field: &str, errors: &mut Vec<WyrdError>) {
    // ponytail: reactions have no total order, so this is a linear scan over
    // one binding's list. Key them if a list ever grows large.
    for (index, reaction) in reactions.iter().enumerate() {
        let repeated = reactions[..index]
            .iter()
            .any(|seen| match (seen, reaction) {
                (Reaction::Destination(seen), Reaction::Destination(reaction)) => {
                    seen.destination == reaction.destination
                }
                _ => seen == reaction,
            });
        if repeated {
            let field = format!("{list_field}[{index}]");
            errors.push(WyrdError::SpecDuplicateBindingOperator {
                message: format!("{field} repeats an earlier {list_field} reaction"),
                details: serde_json::json!({ "field": field, "operator": reaction }),
            });
        }
    }
}

/// One `verified_by` list reachable from a submitted spec, with its field path.
///
/// [`Spec::binding_sites`] is the single enumeration of these locations. A new
/// binding location is added there once, and every validator that consumes it
/// — loader diagnostics, registration refusal, and composite peer ownership —
/// picks it up without re-deriving the list.
pub struct BindingSite<'a> {
    /// Dotted field path of the list on the submitted spec.
    pub field: String,
    /// The bindings authored at this location.
    pub bindings: &'a [VerificationBinding],
    /// The Service component occurrence the bindings verify; `None` when they
    /// verify the owning Card itself.
    pub component: Option<&'a ServiceComponent>,
    /// Whether the list was reached through an inline Agent body.
    ///
    /// Only a Service, a Service component occurrence, and a standalone Agent
    /// may own a binding. An inline Agent decodes `verified_by` because it is
    /// the same `AgentSpec`, so a nested site exists structurally and must be
    /// refused rather than resolved.
    pub nested: bool,
}

impl Spec {
    /// Enumerate every `verified_by` list this spec carries, legal or not.
    ///
    /// Top-level sites are the three legal binding owners. Nested sites are the
    /// inline Agent bodies a Verifier's Agent steps and checks can hold; they
    /// are enumerated so that [`spec_binding_errors`] can refuse them instead
    /// of letting resolution, UID pinning, and relationship derivation run on a
    /// binding the contract does not allow.
    #[must_use]
    pub fn binding_sites(&self) -> Vec<BindingSite<'_>> {
        let mut sites = Vec::new();
        match self {
            Self::Agent(agent) => {
                sites.push(BindingSite {
                    field: "spec.verified_by".to_owned(),
                    bindings: &agent.verified_by,
                    component: None,
                    nested: false,
                });
            }
            Self::Repository(repository) => {
                sites.push(BindingSite {
                    field: "spec.verified_by".to_owned(),
                    bindings: &repository.verified_by,
                    component: None,
                    nested: false,
                });
            }
            Self::Service(service) => {
                sites.push(BindingSite {
                    field: "spec.verified_by".to_owned(),
                    bindings: &service.verified_by,
                    component: None,
                    nested: false,
                });
                for (index, component) in service.components.iter().enumerate() {
                    sites.push(BindingSite {
                        field: format!("spec.components[{index}].verified_by"),
                        bindings: &component.verified_by,
                        component: Some(component),
                        nested: false,
                    });
                }
            }
            Self::Verifier(verifier) => {
                for (prefix, call) in verifier.agent_calls() {
                    if let InlineableRef::Inline(agent) = &call.agent {
                        push_nested_agent(agent, &format!("{prefix}.agent"), &mut sites);
                    }
                }
            }
            Self::Data(_)
            | Self::Model(_)
            | Self::Prompt(_)
            | Self::Mcp(_)
            | Self::Artifact(_)
            | Self::Experiment(_) => {}
        }
        sites
    }
}

/// Record one inline Agent body's binding list as a nested site.
fn push_nested_agent<'a>(agent: &'a AgentSpec, prefix: &str, sites: &mut Vec<BindingSite<'a>>) {
    sites.push(BindingSite {
        field: format!("{prefix}.verified_by"),
        bindings: &agent.verified_by,
        component: None,
        nested: true,
    });
}

/// Return every verification-binding error one submitted spec carries.
///
/// This is the one entry point for binding validation. It refuses any binding
/// authored inside an inline Agent body and runs
/// [`binding_validation_errors`] on each legal top-level list, so the loader
/// and the registration path cannot drift apart on either question.
#[must_use]
pub fn spec_binding_errors(spec: &Spec) -> Vec<WyrdError> {
    spec.binding_sites()
        .into_iter()
        .flat_map(|site| {
            if site.nested {
                if site.bindings.is_empty() {
                    Vec::new()
                } else {
                    vec![nested_binding_error(&site.field)]
                }
            } else {
                binding_validation_errors(site.bindings, &site.field)
            }
        })
        .collect()
}

/// Build the refusal for a binding authored outside a legal location.
fn nested_binding_error(field: &str) -> WyrdError {
    WyrdError::registry_invalid_card_spec(format!(
        "{field} is not a verification binding location; bind on a Service, \
         a Service component occurrence, or a standalone Agent"
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::collections::BTreeMap;
    use wyrd_semver::{VersionBlock, VersionSpec};

    use super::{binding_validation_errors, spec_binding_errors, validate_composition};
    use crate::api_version::ApiVersion;
    use crate::card::verifier::{OWNER_OCCURRENCE_KEY, VerificationBinding};
    use crate::envelope::Spec;
    use crate::envelope::{CardKind, Metadata};
    use crate::graph::{GraphError, GraphSubmission, RootPick};
    use crate::reference::CardRef;
    use crate::registry::CardSubmission;

    /// Build a stable Card reference for composition fixtures.
    ///
    /// # Panics
    /// Panics when the fixture Card name or version is not a valid
    /// typed identifier.
    fn card_ref(kind: CardKind, name: &str) -> CardRef {
        CardRef {
            kind,
            name: name.parse().expect("test Card name is valid"),
            version: VersionBlock::parse("1.0.0").expect("test version is valid"),
            uid: None,
        }
    }

    /// Build a graph-ready submission around a JSON spec fixture.
    ///
    /// # Panics
    /// Panics when the fixture Card name or version is not a valid
    /// typed identifier.
    fn submission(kind: CardKind, name: &str, spec: serde_json::Value) -> CardSubmission {
        let card_ref = card_ref(kind.clone(), name);
        CardSubmission {
            api_version: ApiVersion::v1(),
            kind,
            metadata: Metadata {
                name: card_ref.name,
                version: Some(VersionSpec::Pin(card_ref.version)),
                bump: None,
                uid: None,
                labels: BTreeMap::default(),
                annotations: BTreeMap::default(),
                spec_hash: None,
                artifact_hash: None,
                origin: None,
            },
            spec,
            artifacts: Vec::new(),
        }
    }

    /// Build the empty Service body used by composition tests.
    fn service_spec() -> serde_json::Value {
        json!({})
    }

    /// Build the smallest valid Verifier body used by composition tests: one
    /// assertion over one JSON input.
    fn verifier_spec() -> serde_json::Value {
        json!({
            "inputs": { "payload": { "type": "json" } },
            "requirements": [{
                "id": "present",
                "statement": "The payload is present.",
                "check": { "kind": "assert", "path": "inputs.payload", "operator": "is_not_null" },
            }],
        })
    }

    /// Decode submissions whose versions and siblings are already exact.
    ///
    /// # Panics
    /// Panics when a spec does not decode.
    fn graph<const N: usize>(submissions: [CardSubmission; N]) -> Vec<GraphSubmission> {
        submissions
            .into_iter()
            .map(|submission| GraphSubmission::decode(submission).expect("test spec decodes"))
            .collect()
    }

    /// Build one `verified_by` entry binding `verifier` with an inline activation.
    fn binding(verifier: &CardRef) -> serde_json::Value {
        json!({ "verifier": verifier, "runs_on": { "kind": "schedule", "cron": "0 * * * *" } })
    }

    /// Reject a Service whose components repeat an alias.
    ///
    /// # Panics
    /// Panics when the submission is accepted or refused for another reason.
    #[test]
    fn rejects_duplicate_component_alias() {
        let prompt = card_ref(CardKind::Prompt, "system");
        let service = submission(
            CardKind::Service,
            "app",
            json!({ "components": [
                { "alias": "retriever", "ref": prompt },
                { "alias": "retriever", "ref": prompt },
            ] }),
        );
        let root = RootPick {
            root: card_ref(CardKind::Service, "app"),
        };

        let error = validate_composition(&graph([service]), &root)
            .expect_err("component aliases are unique within a Service");

        assert!(matches!(
            error,
            GraphError::InvalidSpec { message } if message.contains("spec.components[1].alias")
        ));
    }

    /// Reject a component alias equal to the reserved owner occurrence key.
    ///
    /// # Panics
    /// Panics when the submission is accepted or refused for another reason.
    #[test]
    fn rejects_reserved_owner_occurrence_alias() {
        let prompt = card_ref(CardKind::Prompt, "system");
        let service = submission(
            CardKind::Service,
            "app",
            json!({ "components": [{ "alias": OWNER_OCCURRENCE_KEY, "ref": prompt }] }),
        );
        let root = RootPick {
            root: card_ref(CardKind::Service, "app"),
        };

        let error = validate_composition(&graph([service]), &root)
            .expect_err("the owner occurrence key is not a component alias");

        assert!(matches!(
            error,
            GraphError::InvalidSpec { message } if message.contains("is reserved")
        ));
    }

    /// Reject a Verifier modeled as a Service-owned component.
    ///
    /// # Panics
    /// Panics when the submission is accepted, or when the refusal is not the
    /// peer-only component error naming that alias, field, and Verifier.
    #[test]
    fn rejects_peer_only_service_component() {
        let verifier = card_ref(CardKind::Verifier, "quality");
        let service = submission(
            CardKind::Service,
            "app",
            json!({
                "components": [{
                    "alias": "quality",
                    "ref": verifier,
                }]
            }),
        );
        let root = RootPick {
            root: card_ref(CardKind::Service, "app"),
        };

        let error = validate_composition(&graph([service]), &root)
            .expect_err("Verifier cannot be a Service component");

        assert!(matches!(
            error,
            GraphError::InvalidServiceComponentKind {
                alias,
                field,
                component,
                ..
            } if alias == "quality"
                && field == "spec.components[0].ref"
                && component.kind == CardKind::Verifier
        ));
    }

    /// Reject a Verifier peer in a Service-root bundle when no submission binds it.
    ///
    /// # Panics
    /// Panics when the bundle is accepted, or when the refusal is not the
    /// unbound-peer error naming that Verifier.
    #[test]
    fn rejects_unbound_verifier_in_service_root_bundle() {
        let service = submission(CardKind::Service, "app", service_spec());
        let verifier = submission(CardKind::Verifier, "quality", verifier_spec());
        let root = RootPick {
            root: card_ref(CardKind::Service, "app"),
        };

        let error = validate_composition(&graph([service, verifier]), &root)
            .expect_err("Service-root Verifier requires a local binding");

        assert!(matches!(
            error,
            GraphError::UnboundVerifierPeer { peer, .. }
                if peer.kind == CardKind::Verifier && peer.name.as_str() == "quality"
        ));
    }

    /// Accept a Service-root Verifier peer when the submitted Service binds it.
    ///
    /// # Panics
    /// Panics when the bound Verifier peer is refused.
    #[test]
    fn accepts_bound_verifier_in_service_root_bundle() {
        let verifier_ref = card_ref(CardKind::Verifier, "quality");
        let service = submission(
            CardKind::Service,
            "app",
            json!({ "verified_by": [binding(&verifier_ref)] }),
        );
        let verifier = submission(CardKind::Verifier, "quality", verifier_spec());
        let root = RootPick {
            root: card_ref(CardKind::Service, "app"),
        };

        validate_composition(&graph([service, verifier]), &root)
            .expect("bound Verifier is a valid Service peer");
    }

    /// Accept a Verifier peer bound to one component occurrence in a Service-root bundle.
    ///
    /// # Panics
    /// Panics when the component-bound Verifier peer is refused.
    #[test]
    fn accepts_component_bound_verifier_in_service_root_bundle() {
        let verifier_ref = card_ref(CardKind::Verifier, "quality");
        let model_ref = card_ref(CardKind::Model, "classifier");
        let service = submission(
            CardKind::Service,
            "app",
            json!({
                "components": [{
                    "alias": "classifier",
                    "ref": model_ref,
                    "verified_by": [binding(&verifier_ref)],
                }]
            }),
        );
        let verifier = submission(CardKind::Verifier, "quality", verifier_spec());
        let root = RootPick {
            root: card_ref(CardKind::Service, "app"),
        };

        validate_composition(&graph([service, verifier]), &root)
            .expect("component-bound Verifier is a valid Service peer");
    }

    /// Preserve standalone Verifier registration without requiring a binding.
    ///
    /// # Panics
    /// Panics when a standalone Verifier submission is refused.
    #[test]
    fn accepts_standalone_verifier_submission() {
        let verifier = submission(CardKind::Verifier, "quality", verifier_spec());
        let root = RootPick {
            root: card_ref(CardKind::Verifier, "quality"),
        };

        validate_composition(&graph([verifier]), &root).expect("standalone Verifier remains valid");
    }

    /// Reject two bindings to the same exact Verifier version on one subject.
    ///
    /// # Panics
    /// Panics when the binding fixtures fail to decode, or when the repeated
    /// Verifier is not reported as the single stable duplicate-binding error.
    #[test]
    fn publication_validation_rejects_duplicate_targets() {
        let verifier = card_ref(CardKind::Verifier, "quality");
        let bindings: Vec<VerificationBinding> =
            serde_json::from_value(json!([binding(&verifier), binding(&verifier)]))
                .expect("binding fixtures decode");

        let errors = binding_validation_errors(&bindings, "spec.verified_by");

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(
            errors[0].code(),
            "WYRD_SPEC_400_DUPLICATE_VERIFICATION_BINDING"
        );
    }

    /// Reject a `verifier` reference naming any Card kind but `Verifier`.
    ///
    /// # Panics
    /// Panics when the binding fixture fails to decode, or when the wrong-kind
    /// target is not reported as the single stable invalid-Verifier-ref error.
    #[test]
    fn binding_validation_rejects_non_verifier_verifier_ref() {
        let bindings: Vec<VerificationBinding> =
            serde_json::from_value(json!([binding(&card_ref(CardKind::Model, "classifier"))]))
                .expect("binding fixture decodes");

        let errors = binding_validation_errors(&bindings, "spec.verified_by");

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code(), "WYRD_SPEC_400_INVALID_VERIFIER_REF_KIND");
    }

    /// Reject two bindings to one Verifier version that differ only by UID.
    ///
    /// Registry resolution, authorization, and graph ordering all key on
    /// [`crate::reference::CardRef::identity_key`], which ignores the optional
    /// server-managed UID. Duplicate detection has to use the same key, or a
    /// direct HTTP caller can bind one exact version twice by presenting the
    /// UID on only one copy.
    ///
    /// # Panics
    /// Panics when the binding fixtures fail to decode, when the test UID is
    /// not a valid [`crate::ids::CardUid`], or when the duplicate is not
    /// reported as the single stable duplicate-binding error.
    #[test]
    fn binding_validation_rejects_duplicate_verifier_differing_only_by_uid() {
        let verifier = card_ref(CardKind::Verifier, "quality");
        let mut uid_bearing = verifier.clone();
        uid_bearing.uid = Some(
            crate::ids::CardUid::new("01890f28-7c4a-7cc3-98e7-4f4a3c2d1b11")
                .expect("test uid is valid"),
        );
        let bindings: Vec<VerificationBinding> =
            serde_json::from_value(json!([binding(&verifier), binding(&uid_bearing)]))
                .expect("binding fixtures decode");

        let errors = binding_validation_errors(&bindings, "spec.verified_by");

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(
            errors[0].code(),
            "WYRD_SPEC_400_DUPLICATE_VERIFICATION_BINDING"
        );
    }

    /// Reject one list repeating a destination, even under another message,
    /// or an identical HTTP request, and accept distinct reactions.
    ///
    /// # Panics
    /// Panics when a binding fixture fails to decode, or when a repeated
    /// reaction is not reported as the single stable duplicate error.
    #[test]
    fn binding_validation_rejects_duplicate_reactions() {
        let errors = |on_failure: serde_json::Value| {
            let bindings: Vec<VerificationBinding> = serde_json::from_value(json!([{
                "verifier": card_ref(CardKind::Verifier, "quality"),
                "runs_on": { "kind": "schedule", "cron": "0 * * * *" },
                "on_failure": on_failure,
            }]))
            .expect("binding fixture decodes");
            binding_validation_errors(&bindings, "spec.verified_by")
        };
        let hook = json!({"kind": "http", "method": "post", "url": "https://hooks.example.com/a"});
        let oncall = json!({"kind": "destination", "destination": "oncall"});
        let reworded =
            json!({"kind": "destination", "destination": "oncall", "message": "{{summary}}"});
        for repeated in [json!([hook, hook]), json!([oncall, hook, reworded])] {
            let errors = errors(repeated);
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].code(), "WYRD_SPEC_400_DUPLICATE_BINDING_OPERATOR");
        }
        assert!(errors(json!([hook, oncall])).is_empty());
    }

    /// Refuse the retired reference forms of an activation and a reaction.
    ///
    /// # Panics
    /// Panics when a binding naming a Trigger or Operator Card decodes.
    #[test]
    fn binding_refuses_activation_and_reaction_references() {
        for (field, value) in [
            (
                "runs_on",
                json!({"kind": "Trigger", "name": "hourly", "version": "1.0.0"}),
            ),
            ("runs_on", json!("./hourly.yaml")),
            (
                "on_failure",
                json!([{"kind": "Operator", "name": "page", "version": "1.0.0"}]),
            ),
            ("on_failure", json!(["./page.yaml"])),
        ] {
            let mut binding = json!({"verifier": card_ref(CardKind::Verifier, "quality")});
            binding[field] = value.clone();
            assert!(
                serde_json::from_value::<VerificationBinding>(binding).is_err(),
                "{field}: {value}"
            );
        }
    }

    /// Refuse a binding carried by a Verifier Agent check's inline Agent.
    ///
    /// # Panics
    /// Panics when the Verifier spec fails to decode, or when the nested binding
    /// is not refused as the single stable invalid-card-spec error.
    #[test]
    fn spec_binding_errors_refuse_an_agent_check_inline_agent_binding() {
        let spec = Spec::from_kind_and_value(
            &CardKind::Verifier,
            json!({
                "requirements": [{
                    "id": "helpful",
                    "statement": "The answer is helpful.",
                    "check": {
                        "kind": "agent",
                        "agent": {
                            "prompt": card_ref(CardKind::Prompt, "judge"),
                            "execution_route": {"kind": "native"},
                            "verified_by": [binding(&card_ref(CardKind::Verifier, "quality"))],
                        },
                    },
                }],
            }),
        )
        .expect("the inline Agent body still decodes");

        let errors = spec_binding_errors(&spec);

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code(), "WYRD_REGISTRY_400_INVALID_CARD_SPEC");
    }

    /// Keep an inline check Agent with no bindings acceptable.
    ///
    /// # Panics
    /// Panics when the Verifier spec fails to decode, or when a binding-free
    /// inline Agent produces any error.
    #[test]
    fn spec_binding_errors_accept_an_inline_agent_without_bindings() {
        let spec = Spec::from_kind_and_value(
            &CardKind::Verifier,
            json!({
                "requirements": [{
                    "id": "helpful",
                    "statement": "The answer is helpful.",
                    "check": {
                        "kind": "agent",
                        "agent": {
                            "prompt": card_ref(CardKind::Prompt, "judge"),
                            "execution_route": {"kind": "native"},
                        },
                    },
                }],
            }),
        )
        .expect("the inline Agent body decodes");

        assert!(spec_binding_errors(&spec).is_empty());
    }
}
