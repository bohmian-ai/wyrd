//! Experiment Card spec.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::card::common::{NonSecretValue, ParameterValue};
use crate::reference::Ref;

/// Grouping and comparison context for related Runs.
///
/// An Experiment declares what its Runs are about. Which Runs belong to it,
/// their metrics, and the best of them are read from recorded Runs, never
/// authored here.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExperimentSpec {
    /// Experiment type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment_type: Option<String>,
    /// Experiment description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Primary target Cards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_refs: Vec<Ref>,
    /// Default parameters applied to runs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_parameters: BTreeMap<String, ParameterValue>,
    /// Artifact references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub card_refs: Vec<Ref>,
    /// Free-form details.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, NonSecretValue>,
}

#[cfg(test)]
mod tests {
    use crate::envelope::Card;
    use crate::format;

    /// An Experiment declares what its Runs are about; Run membership,
    /// summary metrics and a best Run are not authored fields.
    ///
    /// # Panics
    /// Panics when the plain Experiment is refused or an authored Run
    /// projection decodes.
    #[test]
    fn run_membership_and_summaries_are_not_authored() {
        let experiment = "apiVersion: wyrd/v1\nkind: Experiment\nmetadata:\n  name: ranking\n  version: 1.0.0\nspec:\n  description: Ranking trials\n";
        let _: Card = format::yaml::from_str(experiment).expect("an Experiment decodes");
        for authored in ["run_refs: []", "summary_metrics: []", "best_run_ref: null"] {
            let refused: Result<Card, _> =
                format::yaml::from_str(&format!("{experiment}  {authored}\n"));
            assert!(refused.is_err(), "{authored} must not decode");
        }
    }
}
