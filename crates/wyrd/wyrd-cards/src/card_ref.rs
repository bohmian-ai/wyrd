//! Python-boundary card reference types: `CardRef` and `Kind`.

use pyo3::prelude::*;
use pyo3::types::PyAny;
use wyrd_semver::VersionBlock;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::reference::CardRef;
use wyrd_utils::py::{WyrdPyError, WyrdPyResult};

/// Wyrd card kind exposed to Python.
#[pyclass(module = "wyrd.cards", name = "CardKind", eq, eq_int, from_py_object)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Data Card.
    Data,
    /// Model Card.
    Model,
    /// Experiment Card.
    Experiment,
    /// Prompt Card.
    Prompt,
    /// Agent Card.
    Agent,
    /// Verifier Card.
    Verifier,
    /// Service Card.
    Service,
    /// Policy Card.
    Policy,
    /// MCP Card.
    Mcp,
    /// Audit Card.
    Audit,
    /// Artifact Card.
    Artifact,
    /// Trigger Card.
    Trigger,
    /// Operator Card.
    Operator,
    /// Source Card.
    Source,
    /// Repository Card.
    Repository,
    /// Unknown/external card kind.
    External,
    /// Requirement Card.
    Requirement,
    /// Requirement Set Card.
    RequirementSet,
}

impl Kind {
    fn wire_name(self) -> &'static str {
        match self {
            Self::Data => "Data",
            Self::Model => "Model",
            Self::Experiment => "Experiment",
            Self::Prompt => "Prompt",
            Self::Agent => "Agent",
            Self::Verifier => "Verifier",
            Self::Service => "Service",
            Self::Policy => "Policy",
            Self::Mcp => "Mcp",
            Self::Audit => "Audit",
            Self::Artifact => "Artifact",
            Self::Trigger => "Trigger",
            Self::Operator => "Operator",
            Self::Source => "Source",
            Self::Repository => "Repository",
            Self::External => "External",
            Self::Requirement => "Requirement",
            Self::RequirementSet => "RequirementSet",
        }
    }

    fn into_card_kind(self) -> CardKind {
        match self {
            Self::Data => CardKind::Data,
            Self::Model => CardKind::Model,
            Self::Experiment => CardKind::Experiment,
            Self::Prompt => CardKind::Prompt,
            Self::Agent => CardKind::Agent,
            Self::Verifier => CardKind::Verifier,
            Self::Service => CardKind::Service,
            Self::Policy => CardKind::Policy,
            Self::Mcp => CardKind::Mcp,
            Self::Audit => CardKind::Audit,
            Self::Artifact => CardKind::Artifact,
            Self::Trigger => CardKind::Trigger,
            Self::Operator => CardKind::Operator,
            Self::Source => CardKind::Source,
            Self::Repository => CardKind::Repository,
            Self::External => CardKind::External,
            Self::Requirement => CardKind::Requirement,
            Self::RequirementSet => CardKind::RequirementSet,
        }
    }

    /// Project a native Card kind onto its Python representation.
    pub fn from_card_kind(kind: &CardKind) -> Self {
        match kind {
            CardKind::Data => Self::Data,
            CardKind::Model => Self::Model,
            CardKind::Experiment => Self::Experiment,
            CardKind::Prompt => Self::Prompt,
            CardKind::Agent => Self::Agent,
            CardKind::Verifier => Self::Verifier,
            CardKind::Service => Self::Service,
            CardKind::Policy => Self::Policy,
            CardKind::Mcp => Self::Mcp,
            CardKind::Audit => Self::Audit,
            CardKind::Artifact => Self::Artifact,
            CardKind::Trigger => Self::Trigger,
            CardKind::Operator => Self::Operator,
            CardKind::Source => Self::Source,
            CardKind::Repository => Self::Repository,
            CardKind::External => Self::External,
            CardKind::Requirement => Self::Requirement,
            CardKind::RequirementSet => Self::RequirementSet,
        }
    }
}

#[pymethods]
impl Kind {
    /// Native Wyrd kind wire name.
    #[getter]
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "pyo3 #[pymethods] on a #[pyclass(eq_int)] enum require &self; taking self by value would consume the Python-owned instance"
    )]
    fn name(&self) -> &'static str {
        self.wire_name()
    }

    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "pyo3 #[pymethods] on a #[pyclass(eq_int)] enum require &self; taking self by value would consume the Python-owned instance"
    )]
    fn __repr__(&self) -> String {
        format!("CardKind.{}", self.wire_name())
    }
}

/// Python wrapper for a Wyrd card reference.
///
/// Exposed to Python as `wyrd.cards.CardRef`. Wraps the pure-Rust `CardRef`
/// contract type from `wyrd-spec`. Lives in `wyrd-cards` so the error
/// conversion helpers from `wyrd-utils` are available without a circular dep.
#[derive(Clone, PartialEq)]
#[pyclass(module = "wyrd.cards", name = "CardRef", frozen, eq, from_py_object)]
pub struct CardRefPy(pub CardRef);

#[pymethods]
impl CardRefPy {
    /// Build a `CardRef` from its identity components.
    ///
    /// `kind` accepts the native wire name of a registered card kind
    /// (one of `Data`, `Model`, `Experiment`, `Prompt`, `Agent`,
    /// `Verifier`, `Service`, `Policy`, `Mcp`, `Audit`, `Artifact`,
    /// `Trigger`, `Operator`, `Source`, `Repository`). External
    /// kinds are not constructable from Python in v1.
    /// Identity is `(kind, name, version)`; `uid` optionally pins one row.
    ///
    /// # Errors
    /// Returns a validation error when `kind` is not a registrable Card kind,
    /// or `name`, `version`, or a non-empty `uid` is not well formed. An empty
    /// `uid` is treated as absent.
    #[new]
    #[pyo3(signature = (kind, name, version, *, uid=None))]
    fn __new__(
        kind: &Bound<'_, PyAny>,
        name: &str,
        version: &str,
        uid: Option<&str>,
    ) -> WyrdPyResult<Self> {
        let parsed_kind = parse_kind_input(kind)?;
        let parsed_name = CardName::new(name)
            .map_err(|error| WyrdPyError::from(invalid_identity("name", name, error)))?;
        let parsed_version = VersionBlock::parse(version)
            .map_err(|error| WyrdPyError::from(invalid_identity("version", version, error)))?;
        let parsed_uid = match uid {
            None | Some("") => None,
            Some(value) => Some(
                CardUid::new(value)
                    .map_err(|error| WyrdPyError::from(invalid_identity("uid", value, error)))?,
            ),
        };
        Ok(Self(CardRef {
            kind: parsed_kind,
            name: parsed_name,
            version: parsed_version,
            uid: parsed_uid,
        }))
    }

    /// Card kind.
    #[getter]
    fn kind(&self) -> Kind {
        Kind::from_card_kind(&self.0.kind)
    }

    /// Referenced card name.
    #[getter]
    fn name(&self) -> String {
        self.0.name.to_string()
    }

    /// Exact referenced card version.
    #[getter]
    fn version(&self) -> String {
        self.0.version.to_string()
    }

    /// Optional resolved UID.
    #[getter]
    fn uid(&self) -> Option<String> {
        self.0.uid.as_ref().map(ToString::to_string)
    }

    /// Return this reference as its JSON-compatible `CardRef` mapping.
    ///
    /// This makes `CardRef` satisfy the Python `CardRefLike` protocol, so it
    /// is accepted wherever a boundary takes a `CardRefLike`.
    ///
    /// # Errors
    /// Returns a Wyrd error when serialization or Python conversion fails.
    fn to_dict(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        Ok(wyrd_utils::py::json_to_pyobject(
            py,
            &serde_json::to_value(&self.0)?,
        )?)
    }

    /// The canonical `Kind/name@version[#uid]` text of this reference.
    fn __str__(&self) -> String {
        self.0.to_string()
    }

    fn __repr__(&self) -> String {
        let uid = self
            .0
            .uid
            .as_ref()
            .map_or_else(|| "None".to_string(), |u| format!("'{u}'"));
        format!(
            "CardRef(kind='{}', name='{}', version='{}', uid={})",
            self.0.kind.wire_name(),
            self.0.name,
            self.0.version,
            uid,
        )
    }
}

fn parse_kind_input(value: &Bound<'_, PyAny>) -> Result<CardKind, WyrdError> {
    if let Ok(kind) = value.extract::<Kind>() {
        return Ok(kind.into_card_kind());
    }
    if let Ok(kind) = value.extract::<String>() {
        return parse_native_kind(&kind);
    }
    Err(WyrdError::Validation {
        message: "card ref kind must be a wyrd.cards.Kind or native kind string".to_string(),
        details: serde_json::json!({
            "field": "kind",
            "allowed": native_kind_names(),
        }),
    })
}

fn parse_native_kind(value: &str) -> Result<CardKind, WyrdError> {
    for native in CardKind::native() {
        if native.wire_name() == value {
            return Ok(native);
        }
    }
    Err(WyrdError::Validation {
        message: format!("unknown card kind: {value}"),
        details: serde_json::json!({
            "field": "kind",
            "value": value,
            "allowed": native_kind_names(),
        }),
    })
}

fn native_kind_names() -> Vec<&'static str> {
    CardKind::native()
        .iter()
        .filter_map(CardKind::native_name)
        .collect()
}

fn invalid_identity(field: &str, value: &str, error: impl std::fmt::Display) -> WyrdError {
    WyrdError::Validation {
        message: format!("invalid card ref {field}: {value}"),
        details: serde_json::json!({
            "field": field,
            "value": value,
            "source": error.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_from_external_card_kind_maps_to_external_variant() {
        let result = Kind::from_card_kind(&CardKind::External);
        assert_eq!(result, Kind::External);
    }
}
