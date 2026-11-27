//! Experiment tracking contract: the wire shapes of Run lifecycle, recording,
//! and read operations.
//!
//! An Experiment Card is the versioned comparison group; a Run is one trial
//! inside it. Clients start or resume a Run, record typed [`Metric`] and
//! [`Parameter`] values and exact Card associations in batches, and end it
//! with a terminal [`RunStatus`]. Reads return [`RunRecord`], [`RunSummary`],
//! and bounded [`Page`]s, each reporting whether its history is still
//! [`Recording::Pending`]. Every value is validated here once, so the client
//! refuses an invalid record before queueing it and the server refuses the
//! same record from any other surface.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::card::common::ParameterValue;
use crate::envelope::CardKind;
use crate::error::WyrdError;
use crate::ids::CardName;
use crate::metadata::{LabelKey, LabelValue, Labels};
use crate::reference::CardRef;
use crate::vala::ids::RunId;

/// Most characters a metric, parameter, or Run name, an association context,
/// or a source commit may hold.
pub const MAX_NAME_CHARS: usize = 256;
/// Most characters a Run description or source URI may hold.
pub const MAX_TEXT_CHARS: usize = 4_096;
/// Most metrics one recording batch may carry.
pub const MAX_BATCH_METRICS: usize = 1_000;
/// Most parameters, associations, or label changes one recording batch may
/// carry.
pub const MAX_BATCH_ITEMS: usize = 200;
/// Page size used when a read names none.
pub const DEFAULT_PAGE_LIMIT: u32 = 50;
/// Largest page size a read may request.
pub const MAX_PAGE_LIMIT: u32 = 200;

/// Lifecycle status of a Run.
///
/// Status is lifecycle metadata with start and end times; it is not a writer
/// lease or proof that the producing process is alive.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// The Run accepts records and may be resumed.
    Running,
    /// The Run ended successfully.
    Finished,
    /// The Run ended after an application failure.
    Failed,
    /// The Run was cancelled.
    Killed,
}

impl RunStatus {
    /// Wire spelling of this status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }

    /// Parse a stored wire spelling; `None` for any other text.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Running, Self::Finished, Self::Failed, Self::Killed]
            .into_iter()
            .find(|status| status.as_str() == value)
    }

    /// Whether the Run is closed to new records and resume.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// Whether a read reflects every record its Run accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Recording {
    /// The Run is still running, or accepted records are not all visible
    /// yet; the history is usable for progress and may grow.
    Pending,
    /// The Run is terminal and every record it accepted is visible.
    Complete,
}

/// Role of a Card associated with a Run.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CardRole {
    /// The Run consumed the Card.
    Input,
    /// The Run produced the Card.
    Output,
}

impl CardRole {
    /// Wire spelling of this role.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
        }
    }

    /// Parse a stored wire spelling; `None` for any other text.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Input, Self::Output]
            .into_iter()
            .find(|role| role.as_str() == value)
    }
}

/// The Experiment a Run starts in or a search reads: a name, which selects
/// the latest Active version, or one exact reference, which is never
/// retargeted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum ExperimentSelector {
    /// The latest Active Experiment of this name; a start declares a minimal
    /// Experiment when none exists.
    Name(CardName),
    /// This exact Experiment version; never created or retargeted.
    Exact(CardRef),
}

/// Where the code that produced a Run came from, recorded independently of
/// any pull request that later uses its results.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExperimentSource {
    /// Exact producing Repository Card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<CardRef>")]
    pub repository: Option<CardRef>,
    /// Producing commit; requires `repository`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
    pub commit: Option<String>,
    /// Notebook, job, or source location. Recorded only; never fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
    pub uri: Option<String>,
    /// Whether the producing checkout had uncommitted changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<bool>")]
    pub dirty: Option<bool>,
}

impl ExperimentSource {
    /// Check the source against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when `repository` is not a
    /// Repository reference, a commit is given without a repository, or a
    /// commit or URI is empty or too long.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if let Some(repository) = &self.repository {
            kind_is("source.repository", repository, &CardKind::Repository)?;
        }
        if let Some(commit) = &self.commit {
            bounded("source.commit", commit, MAX_NAME_CHARS)?;
            if self.repository.is_none() {
                return Err(WyrdError::experiment_invalid_input(
                    "source.commit",
                    "a commit requires the producing repository",
                ));
            }
        }
        if let Some(uri) = &self.uri {
            bounded("source.uri", uri, MAX_TEXT_CHARS)?;
        }
        Ok(())
    }
}

/// One named, immutable setting of a Run.
///
/// The first value recorded for a name is fixed for that Run: recording the
/// same value again succeeds and a different value conflicts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    /// Parameter name.
    name: String,
    /// Typed value: signed 64-bit integer, finite float, string, boolean, or
    /// JSON.
    value: ParameterValue,
}

impl Parameter {
    /// Build a validated parameter.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the name is empty or
    /// too long or a float value is not finite.
    pub fn new(
        name: impl Into<String>,
        value: impl Into<ParameterValue>,
    ) -> Result<Self, WyrdError> {
        let parameter = Self {
            name: name.into(),
            value: value.into(),
        };
        parameter.validate()?;
        Ok(parameter)
    }

    /// Parameter name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Typed parameter value.
    #[must_use]
    pub const fn value(&self) -> &ParameterValue {
        &self.value
    }

    /// Check a decoded parameter against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the name is empty or
    /// too long or a float value is not finite.
    pub fn validate(&self) -> Result<(), WyrdError> {
        bounded("parameter.name", &self.name, MAX_NAME_CHARS)?;
        if let ParameterValue::Float(value) = self.value
            && !value.is_finite()
        {
            return Err(WyrdError::experiment_invalid_input(
                "parameter.value",
                "a float parameter must be finite",
            ));
        }
        Ok(())
    }
}

/// One observed metric sample of a Run.
///
/// A sample is a finite value at a nonnegative step, observed at
/// `timestamp`. Its series is the Run and its name: a Model or Data Card the
/// Run used is a Run association, never a sample field. Repeated samples
/// stay distinct in history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Metric {
    /// Metric name.
    name: String,
    /// Finite observed value.
    value: f64,
    /// Nonnegative training or evaluation step.
    #[serde(default)]
    step: i64,
    /// Observation instant; captured when the sample is logged if omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timestamp: Option<DateTime<Utc>>,
}

impl Metric {
    /// Build a validated sample at step 0.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the name is empty or
    /// too long or the value is not finite.
    pub fn new(name: impl Into<String>, value: f64) -> Result<Self, WyrdError> {
        let metric = Self {
            name: name.into(),
            value,
            step: 0,
            timestamp: None,
        };
        metric.validate()?;
        Ok(metric)
    }

    /// Set the sample's step.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when `step` is negative.
    pub fn with_step(mut self, step: i64) -> Result<Self, WyrdError> {
        self.step = step;
        self.validate()?;
        Ok(self)
    }

    /// Set the instant the sample was observed.
    #[must_use]
    pub const fn with_timestamp(mut self, timestamp: DateTime<Utc>) -> Self {
        self.timestamp = Some(timestamp);
        self
    }

    /// Metric name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Observed value.
    #[must_use]
    pub const fn value(&self) -> f64 {
        self.value
    }

    /// Training or evaluation step.
    #[must_use]
    pub const fn step(&self) -> i64 {
        self.step
    }

    /// Observation instant, when one was set.
    #[must_use]
    pub const fn timestamp(&self) -> Option<DateTime<Utc>> {
        self.timestamp
    }

    /// Check a decoded sample against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the name is empty or
    /// too long, the value is not finite, or the step is negative.
    pub fn validate(&self) -> Result<(), WyrdError> {
        bounded("metric.name", &self.name, MAX_NAME_CHARS)?;
        if !self.value.is_finite() {
            return Err(WyrdError::experiment_invalid_input(
                "metric.value",
                "a metric value must be finite",
            ));
        }
        if self.step < 0 {
            return Err(WyrdError::experiment_invalid_input(
                "metric.step",
                "a metric step must be nonnegative",
            ));
        }
        Ok(())
    }
}

/// One exact Card to associate with a Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CardAssociation {
    /// Exact associated Card.
    pub card: CardRef,
    /// Whether the Run consumed or produced the Card.
    pub role: CardRole,
    /// User-chosen purpose such as `training` or `evaluation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Run-relative logical path of a named Artifact output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl CardAssociation {
    /// Check the association against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the context is empty
    /// or too long, or the path is not a relative `/`-separated path of
    /// non-empty segments without traversal on an Artifact association.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if let Some(context) = &self.context {
            bounded("association.context", context, MAX_NAME_CHARS)?;
        }
        if let Some(path) = &self.path {
            if self.card.kind != CardKind::Artifact {
                return Err(WyrdError::experiment_invalid_input(
                    "association.path",
                    "only an Artifact association has a logical path",
                ));
            }
            validate_logical_path(path)?;
        }
        Ok(())
    }
}

/// Check an association's purpose context such as `training`: non-empty and
/// within the name limit.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `association.context`
/// for any other context.
pub fn validate_context(context: &str) -> Result<(), WyrdError> {
    bounded("association.context", context, MAX_NAME_CHARS)
}

/// Check a Run-relative logical output path such as `plots/roc.png`: at most
/// the text limit, `/`-separated, with no empty, `.` or `..` segment and no
/// backslash, so it never names a location outside the Run's outputs.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `association.path` for
/// any other path.
pub fn validate_logical_path(path: &str) -> Result<(), WyrdError> {
    bounded("association.path", path, MAX_TEXT_CHARS)?;
    if path.contains('\\')
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(WyrdError::experiment_invalid_input(
            "association.path",
            "a logical path is relative, uses /, and has no empty or traversal segment",
        ));
    }
    Ok(())
}

/// One unavailable hardware measurement of a Run's producer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct HardwareLimitation {
    /// Producer that could not measure, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
    pub producer_id: Option<String>,
    /// The unavailable measurement.
    pub measurement: String,
    /// Why it is unavailable.
    pub reason: String,
    /// When the producer observed the limitation.
    pub observed_at: DateTime<Utc>,
}

/// Recorded hardware state of a Run: whether its producer sampled hardware,
/// which measurements were recorded, and which were unavailable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct HardwareRecording {
    /// Whether hardware recording was enabled for the Run.
    pub enabled: bool,
    /// Names of the hardware measurements recorded so far.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub measurements: Vec<String>,
    /// Measurements the producer reported unavailable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limitations: Vec<HardwareLimitation>,
}

/// What one hardware measurement describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum HardwareScope {
    /// The producing host as a whole.
    Host,
    /// The producing process.
    Process,
    /// One CPU core, named by `resource_key`.
    Core,
    /// One network interface, named by `resource_key`.
    Interface,
}

impl HardwareScope {
    /// The scope's wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Process => "process",
            Self::Core => "core",
            Self::Interface => "interface",
        }
    }
}

/// One hardware sample of a Run's producer, kept apart from user metrics.
///
/// A series is the producer, name, scope, resource and unit, so samples of
/// different hosts, cores or interfaces never merge. `sample_interval_ms`
/// is the elapsed interval an interval measurement such as received bytes
/// covers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct HardwareMeasurement {
    /// Producer that took the sample.
    pub producer_id: String,
    /// Measurement name.
    pub name: String,
    /// Finite measured value.
    pub value: f64,
    /// When the producer observed the sample.
    pub observed_at: DateTime<Utc>,
    /// Unit of `value`, such as `percent` or `bytes`.
    pub unit: String,
    /// What the sample describes.
    pub scope: HardwareScope,
    /// Core or interface the sample describes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_key: Option<String>,
    /// Positive elapsed interval the sample covers, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_interval_ms: Option<i64>,
}

impl HardwareMeasurement {
    /// Check the sample against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when a name is empty or
    /// too long, the value is not finite, a core or interface sample names
    /// no resource, or the interval is not positive.
    pub fn validate(&self) -> Result<(), WyrdError> {
        bounded(
            "hardware_measurements.producer_id",
            &self.producer_id,
            MAX_NAME_CHARS,
        )?;
        bounded("hardware_measurements.name", &self.name, MAX_NAME_CHARS)?;
        bounded("hardware_measurements.unit", &self.unit, MAX_NAME_CHARS)?;
        if let Some(resource) = &self.resource_key {
            bounded(
                "hardware_measurements.resource_key",
                resource,
                MAX_NAME_CHARS,
            )?;
        }
        if !self.value.is_finite() {
            return Err(WyrdError::experiment_invalid_input(
                "hardware_measurements.value",
                "a hardware value must be finite",
            ));
        }
        if matches!(self.scope, HardwareScope::Core | HardwareScope::Interface)
            && self.resource_key.is_none()
        {
            return Err(WyrdError::experiment_invalid_input(
                "hardware_measurements.resource_key",
                "a core or interface sample names its resource",
            ));
        }
        if self
            .sample_interval_ms
            .is_some_and(|interval| interval <= 0)
        {
            return Err(WyrdError::experiment_invalid_input(
                "hardware_measurements.sample_interval_ms",
                "a sample interval is positive",
            ));
        }
        Ok(())
    }
}

/// Request to start one fresh Run in an Experiment.
///
/// Retrying with the same `idempotency_key` and content returns the Run the
/// first request started; the same key with other content conflicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct StartRunRequest {
    /// Retry identity of this start.
    pub idempotency_key: Uuid,
    /// The Experiment the Run belongs to.
    pub experiment: ExperimentSelector,
    /// Display and search name of the Run; not its identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_name: Option<String>,
    /// Run description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Run labels.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: Labels,
    /// Active parent Run in the same exact Experiment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<RunId>,
    /// Producing source provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ExperimentSource>,
}

impl StartRunRequest {
    /// Check the request against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when an exact selector is
    /// not an Experiment reference, the Run name or description is empty or
    /// too long, a label key is reserved, or the source is invalid.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if let ExperimentSelector::Exact(experiment) = &self.experiment {
            kind_is("experiment", experiment, &CardKind::Experiment)?;
        }
        if let Some(run_name) = &self.run_name {
            bounded("run_name", run_name, MAX_NAME_CHARS)?;
        }
        if let Some(description) = &self.description {
            bounded("description", description, MAX_TEXT_CHARS)?;
        }
        user_labels(&self.labels)?;
        if let Some(source) = &self.source {
            source.validate()?;
        }
        Ok(())
    }
}

/// What one recording batch does to a Run's description.
///
/// On the wire the field is absent to keep the description, `null` to clear
/// it, and a string to set it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DescriptionChange {
    /// Leave the description as recorded.
    #[default]
    Keep,
    /// Remove the description.
    Clear,
    /// Replace the description with this text.
    Set(String),
}

impl DescriptionChange {
    /// Whether the description is left as recorded.
    #[must_use]
    pub const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

    /// Check the change against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when a set description
    /// is empty or longer than [`MAX_TEXT_CHARS`] characters.
    pub fn validate(&self) -> Result<(), WyrdError> {
        match self {
            Self::Set(description) => bounded("description", description, MAX_TEXT_CHARS),
            Self::Keep | Self::Clear => Ok(()),
        }
    }
}

impl From<Option<String>> for DescriptionChange {
    /// `None` clears the description and text sets it.
    fn from(description: Option<String>) -> Self {
        description.map_or(Self::Clear, Self::Set)
    }
}

impl Serialize for DescriptionChange {
    /// A set description is its text; a cleared one is `null`. A kept one is
    /// skipped by its field and never serialized.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Set(description) => serializer.serialize_str(description),
            Self::Keep | Self::Clear => serializer.serialize_none(),
        }
    }
}

impl<'de> Deserialize<'de> for DescriptionChange {
    /// A present field is a change: `null` clears and text sets.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<String>::deserialize(deserializer).map(Self::from)
    }
}

/// One batch of records for a running Run.
///
/// Retrying with the same `idempotency_key` and content adds nothing; the
/// same key with other content conflicts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RecordRunRequest {
    /// Retry identity of this batch.
    pub idempotency_key: Uuid,
    /// Metric samples, in observation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<Metric>,
    /// Parameters to fix for the Run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<Parameter>,
    /// Labels to set; a repeated key replaces its current value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: Labels,
    /// Description change: absent leaves it, `null` clears it, text sets it.
    #[serde(default, skip_serializing_if = "DescriptionChange::is_keep")]
    #[schemars(with = "Option<String>")]
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub description: DescriptionChange,
    /// Exact Cards to associate with the Run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub associations: Vec<CardAssociation>,
    /// New hardware recording state, when the producer's changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<HardwareRecording>,
    /// Hardware samples of the producer, in observation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hardware_measurements: Vec<HardwareMeasurement>,
    /// Native table outputs this batch binds, each with the rows Bifrost
    /// acknowledged for it since the last report.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table_outputs: Vec<TableOutputRows>,
}

/// Columns every native table output row carries to identify its Run;
/// caller data cannot supply them. The managed `run_id` correlation is the
/// fifth.
pub const TABLE_OUTPUT_IDENTITY_COLUMNS: [&str; 4] = [
    "experiment_card_uid",
    "experiment_name",
    "experiment_version",
    "run_sequence",
];

/// One native table output of a Run and the rows Bifrost acknowledged for
/// it in one delivery.
///
/// Reporting an output binds its logical name to its resolved table for
/// the Run; the reported rows add to the output's accepted total, which the
/// Run's terminal revision retains. Zero rows binds without adding any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TableOutputRows {
    /// Logical output name.
    pub name: String,
    /// Resolved Bifrost table identity.
    pub table_uid: String,
    /// Resolved Bifrost table name, `<namespace>.<name>`.
    pub table_name: String,
    /// Rows Bifrost acknowledged since the last report; nonnegative.
    pub rows: i64,
}

impl TableOutputRows {
    /// Check a logical output name: 1 to 63 ASCII letters, digits, `_` or
    /// `-`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for any other name.
    pub fn validate_name(name: &str) -> Result<(), WyrdError> {
        let valid = (1..=63).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if valid {
            Ok(())
        } else {
            Err(WyrdError::experiment_invalid_input(
                "table_outputs.name",
                "an output name is 1 to 63 ASCII letters, digits, '_' or '-'",
            ))
        }
    }

    /// Check the report against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid name, an
    /// empty table identity, or negative rows.
    pub fn validate(&self) -> Result<(), WyrdError> {
        Self::validate_name(&self.name)?;
        bounded("table_outputs.table_uid", &self.table_uid, MAX_NAME_CHARS)?;
        bounded("table_outputs.table_name", &self.table_name, MAX_NAME_CHARS)?;
        if self.rows < 0 {
            return Err(WyrdError::experiment_invalid_input(
                "table_outputs.rows",
                "acknowledged rows are nonnegative",
            ));
        }
        Ok(())
    }
}

impl RecordRunRequest {
    /// An empty batch under `idempotency_key`.
    #[must_use]
    pub const fn new(idempotency_key: Uuid) -> Self {
        Self {
            idempotency_key,
            metrics: Vec::new(),
            parameters: Vec::new(),
            labels: BTreeMap::new(),
            description: DescriptionChange::Keep,
            associations: Vec::new(),
            hardware: None,
            hardware_measurements: Vec::new(),
            table_outputs: Vec::new(),
        }
    }

    /// Whether the batch records nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.metrics.is_empty()
            && self.parameters.is_empty()
            && self.labels.is_empty()
            && self.description.is_keep()
            && self.associations.is_empty()
            && self.hardware.is_none()
            && self.hardware_measurements.is_empty()
            && self.table_outputs.is_empty()
    }

    /// Check every record of the batch against the published contract.
    ///
    /// Every metric must carry its observation timestamp, and one parameter
    /// name may appear with one value only.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming the first invalid
    /// record or exceeded batch bound.
    pub fn validate(&self) -> Result<(), WyrdError> {
        for (field, len, max) in [
            ("metrics", self.metrics.len(), MAX_BATCH_METRICS),
            (
                "hardware_measurements",
                self.hardware_measurements.len(),
                MAX_BATCH_METRICS,
            ),
            ("parameters", self.parameters.len(), MAX_BATCH_ITEMS),
            ("associations", self.associations.len(), MAX_BATCH_ITEMS),
            ("labels", self.labels.len(), MAX_BATCH_ITEMS),
            ("table_outputs", self.table_outputs.len(), MAX_BATCH_ITEMS),
        ] {
            if len > max {
                return Err(WyrdError::experiment_invalid_input(
                    field,
                    format!("a batch holds at most {max} {field}"),
                ));
            }
        }
        for metric in &self.metrics {
            metric.validate()?;
            if metric.timestamp.is_none() {
                return Err(WyrdError::experiment_invalid_input(
                    "metric.timestamp",
                    "a recorded metric carries its observation timestamp",
                ));
            }
        }
        let mut seen = BTreeMap::new();
        for parameter in &self.parameters {
            parameter.validate()?;
            if let Some(first) = seen.insert(parameter.name(), parameter.value())
                && first != parameter.value()
            {
                return Err(WyrdError::experiment_invalid_input(
                    "parameter.value",
                    format!("parameter {} appears with two values", parameter.name()),
                ));
            }
        }
        user_labels(&self.labels)?;
        self.description.validate()?;
        for association in &self.associations {
            association.validate()?;
        }
        for measurement in &self.hardware_measurements {
            measurement.validate()?;
        }
        let mut outputs = std::collections::BTreeSet::new();
        for output in &self.table_outputs {
            output.validate()?;
            if !outputs.insert(output.name.as_str()) {
                return Err(WyrdError::experiment_invalid_input(
                    "table_outputs.name",
                    format!("output {} appears twice", output.name),
                ));
            }
        }
        for limitation in self.hardware.iter().flat_map(|state| &state.limitations) {
            bounded(
                "hardware.limitations.measurement",
                &limitation.measurement,
                MAX_NAME_CHARS,
            )?;
            bounded(
                "hardware.limitations.reason",
                &limitation.reason,
                MAX_TEXT_CHARS,
            )?;
        }
        Ok(())
    }
}

/// Acknowledgement that the server accepted one recording batch.
///
/// Accepted records are durable; they become readable eventually.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RecordRunResponse {
    /// The Run that accepted the batch.
    pub run_id: RunId,
    /// The Run sequence that accepted it; native table rows delivered after
    /// it carry this sequence.
    pub sequence: i64,
}

/// Request to end a Run with a terminal status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct EndRunRequest {
    /// Retry identity of this end.
    pub idempotency_key: Uuid,
    /// Terminal status: `finished`, `failed`, or `killed`.
    pub status: RunStatus,
}

impl EndRunRequest {
    /// Check the request against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the status is not
    /// terminal.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if self.status.is_terminal() {
            Ok(())
        } else {
            Err(WyrdError::experiment_invalid_input(
                "status",
                "a Run ends finished, failed, or killed",
            ))
        }
    }
}

/// One recorded metric sample, as reads return it.
///
/// A [`RunSummary`] carries the latest point of each series: the largest
/// step, then the latest observation, then the latest accepted record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct MetricPoint {
    /// Metric name.
    pub name: String,
    /// Observed value.
    pub value: f64,
    /// Training or evaluation step.
    pub step: i64,
    /// When the producer observed the sample.
    pub timestamp: DateTime<Utc>,
    /// When the server recorded the sample.
    pub recorded_at: DateTime<Utc>,
}

/// One exact Card associated with a Run, deduplicated by its three fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunCardAssociation {
    /// Exact associated Card.
    pub card: CardRef,
    /// Whether the Run consumed or produced the Card.
    pub role: CardRole,
    /// User-chosen purpose of the association.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
    pub context: Option<String>,
}

/// One native table output a Run has bound: its logical name and the
/// resolved Bifrost table its rows are appended to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunTableOutput {
    /// Logical output name.
    pub name: String,
    /// Resolved Bifrost table identity.
    pub table_uid: String,
    /// Resolved Bifrost table name.
    pub table_name: String,
    /// Rows the Run's accepted writes appended; known once the Run ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<i64>")]
    pub expected_rows: Option<i64>,
}

/// One named Artifact output of a Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunArtifact {
    /// Run-relative logical path.
    pub path: String,
    /// Exact Artifact Card holding the output.
    pub card: CardRef,
    /// When the server recorded the association.
    pub recorded_at: DateTime<Utc>,
    /// Whether this is the path's current selection.
    pub current: bool,
}

/// One stored file of a Run's current Artifact outputs, as the completed
/// object inventory records it.
///
/// `path` is Run-relative: a single-file Artifact's file is its logical path,
/// and a collection's file is the logical path, `/`, then the file's path
/// inside the Artifact. `artifact` and `relative_path` name the exact stored
/// file for preview and download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunFile {
    /// Run-relative file path, the listing's order.
    pub path: String,
    /// Logical output path the Artifact is bound at.
    pub output_path: String,
    /// Exact Artifact Card holding the file.
    pub artifact: CardRef,
    /// The file's path inside the Artifact.
    pub relative_path: String,
    /// Stored byte length.
    pub size_bytes: i64,
    /// Stored content type, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
    pub content_type: Option<String>,
    /// Lowercase hex SHA-256 of the stored bytes.
    pub sha256: String,
    /// When storage recorded the completed object.
    pub recorded_at: DateTime<Utc>,
}

/// A Run with its current metadata, parameters, and latest metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunSummary {
    /// Run identity.
    pub run_id: RunId,
    /// Exact Experiment the Run belongs to.
    pub experiment_ref: CardRef,
    /// Display and search name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
    pub run_name: Option<String>,
    /// Parent Run, for a child trial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<RunId>")]
    pub parent_run_id: Option<RunId>,
    /// Lifecycle status.
    pub status: RunStatus,
    /// When the server started the Run.
    pub started_at: DateTime<Utc>,
    /// When the server ended the Run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<DateTime<Utc>>")]
    pub ended_at: Option<DateTime<Utc>>,
    /// Current description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
    pub description: Option<String>,
    /// Current labels.
    #[serde(default)]
    pub labels: Labels,
    /// Recorded parameters by name.
    #[serde(default)]
    pub parameters: BTreeMap<String, ParameterValue>,
    /// Latest point of each metric series.
    #[serde(default)]
    pub metrics: Vec<MetricPoint>,
    /// Producing source provenance; absent when none was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<ExperimentSource>")]
    pub source: Option<ExperimentSource>,
    /// Whether every accepted record of the Run is visible.
    pub recording: Recording,
}

/// One Run in full: its summary, associated Cards, hardware state and table
/// outputs.
///
/// Metric history and output files are read as separate bounded pages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunRecord {
    /// The Run's summary fields.
    #[serde(flatten)]
    pub summary: RunSummary,
    /// Exact Cards associated with the Run.
    #[serde(default)]
    pub cards: Vec<RunCardAssociation>,
    /// Recorded hardware state.
    #[serde(default)]
    pub hardware: HardwareRecording,
    /// Native table outputs the Run bound.
    #[serde(default)]
    pub table_outputs: Vec<RunTableOutput>,
}

/// One bounded page of a tracking read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct Page<T> {
    /// The page's items, in the read's order.
    pub items: Vec<T>,
    /// Continuation of the same read; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Whether the selected history is complete, independent of whether
    /// another page exists.
    pub recording: Recording,
}

/// Paging of a tracking read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PageRequest {
    /// Continuation a previous page returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Page size, 50 by default and at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl PageRequest {
    /// The page size this request selects.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the limit is zero or
    /// above [`MAX_PAGE_LIMIT`].
    pub fn page_size(&self) -> Result<usize, WyrdError> {
        match self.limit.unwrap_or(DEFAULT_PAGE_LIMIT) {
            limit @ 1..=MAX_PAGE_LIMIT => Ok(limit as usize),
            _ => Err(WyrdError::experiment_invalid_input(
                "limit",
                format!("a page holds 1 to {MAX_PAGE_LIMIT} items"),
            )),
        }
    }
}

/// Comparison a [`MetricPredicate`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    /// Equal.
    Eq,
    /// Not equal.
    Ne,
    /// Less than.
    Lt,
    /// Less than or equal.
    Le,
    /// Greater than.
    Gt,
    /// Greater than or equal.
    Ge,
}

impl Comparison {
    /// Whether `left` compares to `right` under this comparison.
    ///
    /// Nothing holds against a value that has no order, such as NaN.
    #[must_use]
    pub fn holds(self, left: f64, right: f64) -> bool {
        left.partial_cmp(&right).is_some_and(|ordering| match self {
            Self::Eq => ordering.is_eq(),
            Self::Ne => ordering.is_ne(),
            Self::Lt => ordering.is_lt(),
            Self::Le => ordering.is_le(),
            Self::Gt => ordering.is_gt(),
            Self::Ge => ordering.is_ge(),
        })
    }
}

/// A condition on a Run's latest metric value.
///
/// Without a context the predicate matches any series of the name. A Run
/// without the metric satisfies no comparison, `ne` included.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct MetricPredicate {
    /// Metric name.
    pub name: String,
    /// Comparison to apply.
    pub op: Comparison,
    /// Finite value compared against.
    pub value: f64,
}

/// A filter on a Run's associated Cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CardFilter {
    /// Exact associated Model or Data Card.
    pub card: CardRef,
    /// Role the association must have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<CardRole>,
    /// Context the association must have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

/// A filter on a Run's producing source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SourceFilter {
    /// Exact producing Repository Card.
    pub repository: CardRef,
    /// Exact producing commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Direction of a sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    /// Smallest first.
    Asc,
    /// Largest first.
    Desc,
}

/// Explicit order of a Run search. Missing values come last and the Run id
/// breaks ties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "by", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunSort {
    /// By server start time.
    StartedAt {
        /// Sort direction.
        direction: SortDirection,
    },
    /// By server end time.
    EndedAt {
        /// Sort direction.
        direction: SortDirection,
    },
    /// By the latest value of one metric series: "best" is this sort with an
    /// explicit direction.
    Metric {
        /// Metric name.
        name: String,
        /// Sort direction.
        direction: SortDirection,
    },
}

/// A search over Runs. Every filter given must hold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RunQuery {
    /// Experiment to search; a name resolves once per search and its cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<ExperimentSelector>,
    /// Statuses to include; empty includes running and terminal Runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<RunStatus>,
    /// Exact Model or Data associations the Run must have.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<CardFilter>,
    /// Labels the Run must carry with these values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: Labels,
    /// Parameters the Run must have recorded with these values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, ParameterValue>,
    /// Conditions on the Run's latest metric values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<MetricPredicate>,
    /// Producing source the Run must have recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceFilter>,
    /// Parent whose child Runs are selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<RunId>,
    /// Runs to select, any of which may match; empty selects every Run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_ids: Vec<RunId>,
    /// Earliest Run start selected, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_from: Option<DateTime<Utc>>,
    /// Run start selected Runs precede, exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_before: Option<DateTime<Utc>>,
    /// Earliest Run end selected, inclusive; a running Run has no end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_from: Option<DateTime<Utc>>,
    /// Run end selected Runs precede, exclusive; a running Run has no end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_before: Option<DateTime<Utc>>,
    /// Earliest metric observation the metric predicates, metric sort and
    /// returned summaries read, inclusive; their latest is then the latest
    /// within the bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric_observed_from: Option<DateTime<Utc>>,
    /// Metric observation those reads precede, exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric_observed_before: Option<DateTime<Utc>>,
    /// Whether Runs whose recording is still pending are included.
    #[serde(default = "include_pending")]
    pub include_pending: bool,
    /// Order; latest ended first when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<RunSort>,
    /// Continuation a previous page of this same search returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Page size, 50 by default and at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl Default for RunQuery {
    /// Every readable Run, pending recording included, latest ended first.
    fn default() -> Self {
        Self {
            experiment: None,
            statuses: Vec::new(),
            cards: Vec::new(),
            labels: BTreeMap::new(),
            parameters: BTreeMap::new(),
            metrics: Vec::new(),
            source: None,
            parent_run_id: None,
            run_ids: Vec::new(),
            started_from: None,
            started_before: None,
            ended_from: None,
            ended_before: None,
            metric_observed_from: None,
            metric_observed_before: None,
            include_pending: true,
            sort: None,
            cursor: None,
            limit: None,
        }
    }
}

impl RunQuery {
    /// Check the search against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when a selector or filter
    /// names the wrong Card kind, a metric predicate value is not finite, a
    /// supplied pair of bounds is empty or reversed, more Runs are named
    /// than a page holds, or the page size is out of range.
    pub fn validate(&self) -> Result<(), WyrdError> {
        ordered("started", self.started_from, self.started_before)?;
        ordered("ended", self.ended_from, self.ended_before)?;
        ordered(
            "metric_observed",
            self.metric_observed_from,
            self.metric_observed_before,
        )?;
        if self.run_ids.len() > MAX_PAGE_LIMIT as usize {
            return Err(WyrdError::experiment_invalid_input(
                "run_ids",
                format!("names at most {MAX_PAGE_LIMIT} Runs"),
            ));
        }
        if let Some(ExperimentSelector::Exact(experiment)) = &self.experiment {
            kind_is("experiment", experiment, &CardKind::Experiment)?;
        }
        for filter in &self.cards {
            if !matches!(filter.card.kind, CardKind::Model | CardKind::Data) {
                return Err(WyrdError::experiment_invalid_input(
                    "cards.card",
                    "an association filter names an exact Model or Data Card",
                ));
            }
        }
        for predicate in &self.metrics {
            bounded("metrics.name", &predicate.name, MAX_NAME_CHARS)?;
            if !predicate.value.is_finite() {
                return Err(WyrdError::experiment_invalid_input(
                    "metrics.value",
                    "a metric predicate compares against a finite value",
                ));
            }
        }
        if let Some(source) = &self.source {
            kind_is(
                "source.repository",
                &source.repository,
                &CardKind::Repository,
            )?;
        }
        if let Some(RunSort::Metric { name, .. }) = &self.sort {
            bounded("sort.name", name, MAX_NAME_CHARS)?;
        }
        PageRequest {
            cursor: None,
            limit: self.limit,
        }
        .page_size()
        .map(|_| ())
    }
}

/// What orders a metric history page; the direction applies to every key.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MetricHistoryOrder {
    /// Accepted order: sequence, then position in the batch.
    #[default]
    Recorded,
    /// Step, then observation time, then accepted order.
    Step,
    /// Observation time, then accepted order.
    ObservedAt,
}

/// Query of a metric history read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct MetricHistoryQuery {
    /// Earliest observation read, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_from: Option<DateTime<Utc>>,
    /// Observation the read observations precede, exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_before: Option<DateTime<Utc>>,
    /// Page order; accepted order when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<MetricHistoryOrder>,
    /// Direction of the order; ascending when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<SortDirection>,
    /// Continuation a previous page returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Page size, 50 by default and at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Query of a Run artifact listing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct RunArtifactsQuery {
    /// Logical path prefix; empty lists every output.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// Whether earlier selections of each path are listed too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history: bool,
    /// Continuation a previous page returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Page size, 50 by default and at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Query of a Run's stored-file listing: the files of its current Artifact
/// outputs, in path order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct RunFilesQuery {
    /// Case-insensitive substring every listed Run-relative path contains;
    /// empty lists every file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub search: String,
    /// Run-relative path prefix; empty lists every file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix: String,
    /// Prefix of every listed file's recorded content type, such as
    /// `image/`; empty lists every file, and a file stored without a
    /// content type matches only an empty prefix.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_type: String,
    /// Continuation a previous page of the same query returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Page size, 50 by default and at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl MetricHistoryQuery {
    /// Check the read against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the supplied
    /// observation bounds are empty or reversed, or the page size is out of
    /// range.
    pub fn validate(&self) -> Result<(), WyrdError> {
        ordered("observed", self.observed_from, self.observed_before)?;
        PageRequest {
            cursor: None,
            limit: self.limit,
        }
        .page_size()
        .map(|_| ())
    }
}

/// Refuse the bounds `{name}_from` and `{name}_before` when both are given
/// and the lower is not before the upper: a half-open interval that selects
/// nothing is a mistake, not a query.
fn ordered(
    name: &str,
    from: Option<DateTime<Utc>>,
    before: Option<DateTime<Utc>>,
) -> Result<(), WyrdError> {
    match (from, before) {
        (Some(from), Some(before)) if from >= before => Err(WyrdError::experiment_invalid_input(
            format!("{name}_from"),
            format!("must precede {name}_before"),
        )),
        _ => Ok(()),
    }
}

/// Serde default of [`RunQuery::include_pending`].
const fn include_pending() -> bool {
    true
}

/// Refuse `value` for `field` when it is empty or longer than `max`
/// characters.
fn bounded(field: &str, value: &str, max: usize) -> Result<(), WyrdError> {
    if value.is_empty() || value.chars().count() > max {
        return Err(WyrdError::experiment_invalid_input(
            field,
            format!("must hold 1 to {max} characters"),
        ));
    }
    Ok(())
}

/// Refuse `card` for `field` unless it is a `kind` reference.
fn kind_is(field: &str, card: &CardRef, kind: &CardKind) -> Result<(), WyrdError> {
    if &card.kind == kind {
        return Ok(());
    }
    Err(WyrdError::experiment_invalid_input(
        field,
        format!(
            "must be an exact {} reference, not {}",
            kind.wire_name(),
            card.kind.wire_name()
        ),
    ))
}

/// Refuse labels a user may not author: a reserved key or a secret-like
/// value.
fn user_labels(labels: &Labels) -> Result<(), WyrdError> {
    for (key, value) in labels {
        LabelKey::new_user(key.as_str())
            .and_then(|_| LabelValue::new_user(value.as_str()))
            .map_err(|error| {
                WyrdError::experiment_invalid_input(
                    format!("labels.{}", key.as_str()),
                    error.to_string(),
                )
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use uuid::Uuid;

    use super::{
        CardAssociation, CardRole, Comparison, DescriptionChange, EndRunRequest, ExperimentSource,
        HardwareMeasurement, HardwareScope, Metric, Parameter, RecordRunRequest, RunQuery,
        RunStatus, TableOutputRows,
    };
    use crate::card::common::ParameterValue;
    use crate::reference::CardRef;

    /// The stable code every refused tracking value carries.
    const INVALID: &str = "WYRD_EXPERIMENT_422_INVALID_INPUT";

    /// An exact reference of `kind`.
    fn card(kind: &str) -> CardRef {
        format!("{kind}/churn@1.0.0")
            .parse()
            .expect("a canonical reference parses")
    }

    /// A table output report names a valid output once, with nonnegative
    /// rows; anything else is refused before it binds.
    ///
    /// # Panics
    /// Panics when a valid report is refused or an invalid one accepted.
    #[test]
    fn table_output_reports_validate_names_and_rows() {
        let output = |name: &str, rows: i64| TableOutputRows {
            name: name.to_owned(),
            table_uid: "0123".to_owned(),
            table_name: "bifrost.datasets.scores".to_owned(),
            rows,
        };
        let batch = |outputs: Vec<TableOutputRows>| RecordRunRequest {
            table_outputs: outputs,
            ..RecordRunRequest::new(Uuid::now_v7())
        };
        let valid = batch(vec![output("predictions", 0), output("eval-set_2", 3)]);
        assert!(valid.validate().is_ok());
        assert!(!valid.is_empty());
        for refused in [
            batch(vec![output("", 1)]),
            batch(vec![output("has space", 1)]),
            batch(vec![output(&"a".repeat(64), 1)]),
            batch(vec![output("predictions", -1)]),
            batch(vec![output("predictions", 1), output("predictions", 2)]),
        ] {
            assert_eq!(
                refused
                    .validate()
                    .expect_err("an invalid report is refused")
                    .code(),
                INVALID
            );
        }
    }

    /// Typed records accept the full signed 64-bit range and refuse
    /// nonfinite values, negative steps, and invalid hardware samples.
    ///
    /// # Panics
    /// Panics when a valid record is refused or an invalid one accepted.
    #[test]
    fn typed_records_validate_values_steps_and_hardware() {
        let edge = Metric::new("auc", 0.5).and_then(|metric| metric.with_step(i64::MAX));
        assert_eq!(edge.expect("the largest step is valid").step(), i64::MAX);
        assert!(Parameter::new("seed", i64::MIN).is_ok());
        assert!(Parameter::new("nothing", serde_json::Value::Null).is_ok());
        assert_eq!(ParameterValue::from(3_i64), ParameterValue::Int(3));
        let metric = || Metric::new("auc", 0.1);
        for refused in [
            Metric::new("auc", f64::NAN).map(|_| ()),
            Metric::new("auc", f64::INFINITY).map(|_| ()),
            Metric::new("", 0.1).map(|_| ()),
            metric().and_then(|metric| metric.with_step(-1)).map(|_| ()),
            Parameter::new("rate", f64::NAN).map(|_| ()),
            Parameter::new("", 1_i64).map(|_| ()),
        ] {
            assert_eq!(
                refused.expect_err("an invalid record is refused").code(),
                INVALID
            );
        }
        let sample = HardwareMeasurement {
            producer_id: "host-a".to_owned(),
            name: "cpu_percent_per_core".to_owned(),
            value: 12.5,
            observed_at: Utc::now(),
            unit: "percent".to_owned(),
            scope: HardwareScope::Core,
            resource_key: Some("0".to_owned()),
            sample_interval_ms: Some(1_000),
        };
        assert!(sample.validate().is_ok());
        for refused in [
            HardwareMeasurement {
                value: f64::NAN,
                ..sample.clone()
            },
            HardwareMeasurement {
                resource_key: None,
                ..sample.clone()
            },
            HardwareMeasurement {
                sample_interval_ms: Some(0),
                ..sample.clone()
            },
            HardwareMeasurement {
                producer_id: String::new(),
                ..sample.clone()
            },
        ] {
            assert_eq!(
                refused
                    .validate()
                    .expect_err("an invalid sample is refused")
                    .code(),
                INVALID
            );
        }
    }

    /// A decoded batch is held to the same rules as typed constructors:
    /// unknown fields, missing timestamps, timestamps without a zone, and one
    /// parameter with two values are refused.
    ///
    /// # Panics
    /// Panics when a malformed batch decodes and validates.
    #[test]
    fn a_decoded_batch_cannot_bypass_validation() {
        let key = Uuid::now_v7();
        let decode = |body: serde_json::Value| serde_json::from_value::<RecordRunRequest>(body);
        assert!(
            decode(serde_json::json!({
                "idempotency_key": key, "metrics": [{"name": "auc", "value": 0.9, "extra": 1}]
            }))
            .is_err()
        );
        for context in ["model", "data"] {
            assert!(
                decode(serde_json::json!({
                    "idempotency_key": key,
                    "metrics": [{
                        "name": "auc", "value": 0.9, "timestamp": "2026-01-01T00:00:00Z",
                        context: "Model/churn@1.0.0"
                    }]
                }))
                .is_err(),
                "a metric {context} context is refused"
            );
        }
        assert!(
            decode(serde_json::json!({
                "idempotency_key": key,
                "metrics": [{"name": "auc", "value": 0.9, "timestamp": "2026-01-01T00:00:00"}]
            }))
            .is_err()
        );
        let untimed = decode(serde_json::json!({
            "idempotency_key": key, "metrics": [{"name": "auc", "value": 0.9}]
        }))
        .expect("the shape decodes");
        assert_eq!(
            untimed
                .validate()
                .expect_err("a timestamp is required")
                .code(),
            INVALID
        );
        let mut batch = RecordRunRequest::new(key);
        batch.metrics = vec![
            Metric::new("auc", 0.9)
                .expect("valid")
                .with_timestamp(Utc::now()),
        ];
        batch.parameters = vec![
            Parameter::new("depth", 3_i64).expect("valid"),
            Parameter::new("depth", 3_i64).expect("valid"),
        ];
        batch
            .validate()
            .expect("a repeated equal parameter is one value");
        batch
            .parameters
            .push(Parameter::new("depth", 4_i64).expect("valid"));
        assert_eq!(
            batch.validate().expect_err("two values conflict").code(),
            INVALID
        );
        let cleared = decode(serde_json::json!({"idempotency_key": key, "description": null}))
            .expect("null clears the description");
        assert_eq!(cleared.description, DescriptionChange::Clear);
        let kept = decode(serde_json::json!({ "idempotency_key": key })).expect("decodes");
        assert_eq!(kept.description, DescriptionChange::Keep);
        assert_eq!(
            serde_json::to_value(&cleared).expect("serializes")["description"],
            serde_json::Value::Null
        );
    }

    /// Sources, associations, ends, and searches refuse values outside the
    /// contract, and a comparison never holds against a missing value.
    ///
    /// # Panics
    /// Panics when an invalid value is accepted.
    #[test]
    fn sources_paths_ends_and_queries_are_bounded() {
        let orphan = ExperimentSource {
            commit: Some("abc123".to_owned()),
            ..ExperimentSource::default()
        };
        assert_eq!(
            orphan
                .validate()
                .expect_err("a commit needs its repository")
                .code(),
            INVALID
        );
        for path in ["/abs", "a//b", "../up", "a/./b"] {
            let association = CardAssociation {
                card: card("Artifact"),
                role: CardRole::Output,
                context: None,
                path: Some(path.to_owned()),
            };
            assert_eq!(
                association
                    .validate()
                    .expect_err("an unsafe path is refused")
                    .code(),
                INVALID
            );
        }
        let end = EndRunRequest {
            idempotency_key: Uuid::now_v7(),
            status: RunStatus::Running,
        };
        assert_eq!(
            end.validate().expect_err("running is not terminal").code(),
            INVALID
        );
        let query = RunQuery {
            limit: Some(201),
            ..RunQuery::default()
        };
        assert_eq!(
            query.validate().expect_err("the page is bounded").code(),
            INVALID
        );
        assert!(
            serde_json::from_str::<RunQuery>("{}")
                .expect("an empty query decodes")
                .include_pending
        );
        assert!(Comparison::Ne.holds(1.0, 2.0) && !Comparison::Lt.holds(2.0, 1.0));
    }
}
