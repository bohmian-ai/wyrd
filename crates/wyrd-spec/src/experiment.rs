//! Experiment tracking contract: the wire shapes of Run lifecycle, recording,
//! and read operations.
//!
//! An Experiment Card is the versioned comparison group; a Run is one trial
//! inside it. Clients start or resume a Run, record typed [`Metric`] and
//! [`Parameter`] values, output artifacts, and exact registered Cards in
//! batches, and end it with a terminal [`RunStatus`]. Reads return
//! [`RunRecord`], [`RunSummary`], and bounded [`Page`]s. Every value is
//! validated here once, so the client refuses an invalid record before
//! queueing it and the server refuses the same record from any other surface.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::card::common::ParameterValue;
use crate::envelope::CardKind;
use crate::error::{WyrdError, WyrdProblem};
use crate::ids::{CardName, CardUid};
use crate::metadata::{LabelKey, LabelValue, Labels};
use crate::reference::CardRef;
use crate::vala::ids::RunId;

/// Most characters a metric, parameter, or Run name or a source commit may
/// hold.
pub const MAX_NAME_CHARS: usize = 256;
/// Most characters a Run description or source URI may hold.
pub const MAX_TEXT_CHARS: usize = 4_096;
/// Most metrics one recording batch may carry.
pub const MAX_BATCH_METRICS: usize = 1_000;
/// Most parameters, cards, artifacts, or label changes one recording batch may
/// carry.
pub const MAX_BATCH_ITEMS: usize = 200;
/// Page size used when a read names none.
pub const DEFAULT_PAGE_LIMIT: u32 = 50;
/// Largest page size a read may request.
pub const MAX_PAGE_LIMIT: u32 = 200;
/// Fewest Runs one comparison reads.
pub const MIN_COMPARED_RUNS: usize = 2;
/// Most Runs one comparison reads.
pub const MAX_COMPARED_RUNS: usize = 3;
/// Most metric series one batched history read continues.
pub const MAX_METRIC_SERIES: usize = 12;
/// Hardware samples one page holds.
pub const HARDWARE_PAGE: usize = 2_000;
/// Native table references one page holds.
pub const RUN_TABLE_PAGE: usize = 50;
/// Rows one native table preview holds.
pub const TABLE_PREVIEW_ROWS: usize = 50;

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

/// Kind of output recorded in `bifrost.experiments.artifacts`.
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
pub enum RunArtifactKind {
    /// A file or plot stored in object storage.
    File,
    /// A native Bifrost analytical table reference.
    Table,
}

impl RunArtifactKind {
    /// Wire spelling of this artifact kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Table => "table",
        }
    }

    /// Parse a stored wire spelling; `None` for any other text.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::File, Self::Table]
            .into_iter()
            .find(|kind| kind.as_str() == value)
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

/// One named output to record in `bifrost.experiments.artifacts`.
///
/// Internally tagged by `kind` (`file` or `table`), so cross-kind field
/// combinations are unrepresentable by construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecordArtifact {
    /// A file or plot stored in object storage.
    File {
        /// Run-relative logical output path.
        path: String,
        /// Physical storage path of the uploaded file.
        storage_path: String,
    },
    /// A native Bifrost analytical table reference.
    Table {
        /// Run-relative logical output name.
        path: String,
        /// Resolved Bifrost table identity.
        table_uid: String,
        /// Resolved Bifrost table name (`<namespace>.<name>`).
        table_name: String,
    },
}

impl RecordArtifact {
    /// Run-relative logical output path.
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::File { path, .. } | Self::Table { path, .. } => path,
        }
    }

    /// Artifact kind discriminator.
    #[must_use]
    pub const fn kind(&self) -> RunArtifactKind {
        match self {
            Self::File { .. } => RunArtifactKind::File,
            Self::Table { .. } => RunArtifactKind::Table,
        }
    }

    /// Check the artifact reference against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the path is unsafe or
    /// any reference field is empty or too long.
    pub fn validate(&self) -> Result<(), WyrdError> {
        validate_logical_path(self.path())?;
        match self {
            Self::File { storage_path, .. } => {
                bounded("artifacts.storage_path", storage_path, MAX_TEXT_CHARS)?;
            }
            Self::Table {
                path,
                table_uid,
                table_name,
            } => {
                validate_table_output_name(path)?;
                bounded("artifacts.table_uid", table_uid, MAX_NAME_CHARS)?;
                bounded("artifacts.table_name", table_name, MAX_NAME_CHARS)?;
            }
        }
        Ok(())
    }
}

/// Check a native table output name: 1 to 63 ASCII letters, digits, `_` or
/// `-`.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for any other name.
pub fn validate_table_output_name(name: &str) -> Result<(), WyrdError> {
    let valid = (1..=63).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if valid {
        Ok(())
    } else {
        Err(WyrdError::experiment_invalid_input(
            "artifacts.path",
            "a table output name is 1 to 63 ASCII letters, digits, '_' or '-'",
        ))
    }
}

/// Check a Run-relative logical output path such as `plots/roc.png`: at most
/// the text limit, `/`-separated, with no empty, `.` or `..` segment and no
/// backslash, so it never names a location outside the Run's outputs.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `artifacts.path` for
/// any other path.
pub fn validate_logical_path(path: &str) -> Result<(), WyrdError> {
    bounded("artifacts.path", path, MAX_TEXT_CHARS)?;
    if path.contains('\\')
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(WyrdError::experiment_invalid_input(
            "artifacts.path",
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

/// One hardware sample of a Run's producer, kept apart from user metrics.
///
/// Measurement names retain their host, core, interface, or process meaning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct HardwareMeasurement {
    /// Measurement name.
    pub name: String,
    /// Finite measured value.
    pub value: f64,
    /// When the producer observed the sample.
    pub observed_at: DateTime<Utc>,
}

impl HardwareMeasurement {
    /// Check the sample against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the name is empty or
    /// too long or the value is not finite.
    pub fn validate(&self) -> Result<(), WyrdError> {
        bounded("hardware_measurements.name", &self.name, MAX_NAME_CHARS)?;
        if !self.value.is_finite() {
            return Err(WyrdError::experiment_invalid_input(
                "hardware_measurements.value",
                "a hardware value must be finite",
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
    /// Exact registered Cards to link to the Run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<CardRef>,
    /// File/plot or native table references to record for the Run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<RecordArtifact>,
    /// New hardware recording state, when the producer's changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<HardwareRecording>,
    /// Hardware samples of the producer, in observation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hardware_measurements: Vec<HardwareMeasurement>,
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
            cards: Vec::new(),
            artifacts: Vec::new(),
            hardware: None,
            hardware_measurements: Vec::new(),
        }
    }

    /// Whether the batch records nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.metrics.is_empty()
            && self.parameters.is_empty()
            && self.labels.is_empty()
            && self.description.is_keep()
            && self.cards.is_empty()
            && self.artifacts.is_empty()
            && self.hardware.is_none()
            && self.hardware_measurements.is_empty()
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
            ("cards", self.cards.len(), MAX_BATCH_ITEMS),
            ("artifacts", self.artifacts.len(), MAX_BATCH_ITEMS),
            ("labels", self.labels.len(), MAX_BATCH_ITEMS),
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
        for artifact in &self.artifacts {
            artifact.validate()?;
        }
        for measurement in &self.hardware_measurements {
            measurement.validate()?;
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

/// One exact registered Card linked to a Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunCardAssociation {
    /// Exact registered Card.
    pub card: CardRef,
}

/// One named output of a Run: a stored file reference or a native Bifrost
/// table reference.
///
/// Internally tagged by `kind` (`file` or `table`), so cross-kind field
/// combinations are unrepresentable by construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunArtifact {
    /// A file or plot stored in object storage.
    File {
        /// Run-relative logical path.
        path: String,
        /// Physical storage path in `bifrost.storage.objects`.
        storage_path: String,
        /// Exact Artifact Card holding the stored file, when resolved.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(schema_with = "crate::schema::skipped_option::<CardRef>")]
        card_ref: Option<CardRef>,
        /// File path inside `card_ref`, usable directly with `artifacts.download` and `artifacts.open`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(schema_with = "crate::schema::skipped_option::<String>")]
        relative_path: Option<String>,
        /// When the server recorded the artifact reference.
        recorded_at: DateTime<Utc>,
        /// Whether this is the path's current selection.
        current: bool,
    },
    /// A native Bifrost analytical table reference.
    Table {
        /// Run-relative logical path.
        path: String,
        /// Resolved Bifrost table identity.
        table_uid: String,
        /// Resolved Bifrost table name (`<namespace>.<name>`).
        table_name: String,
        /// When the server recorded the artifact reference.
        recorded_at: DateTime<Utc>,
        /// Whether this is the path's current selection.
        current: bool,
    },
}

impl RunArtifact {
    /// Run-relative logical output path.
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::File { path, .. } | Self::Table { path, .. } => path,
        }
    }

    /// Exact Artifact Card holding a `file` output, when resolved.
    #[must_use]
    pub fn card_ref(&self) -> Option<&CardRef> {
        match self {
            Self::File { card_ref, .. } => card_ref.as_ref(),
            Self::Table { .. } => None,
        }
    }

    /// File path inside `card_ref` for a `file` output, when resolved.
    #[must_use]
    pub fn relative_path(&self) -> Option<&str> {
        match self {
            Self::File { relative_path, .. } => relative_path.as_deref(),
            Self::Table { .. } => None,
        }
    }

    /// Artifact kind discriminator.
    #[must_use]
    pub const fn kind(&self) -> RunArtifactKind {
        match self {
            Self::File { .. } => RunArtifactKind::File,
            Self::Table { .. } => RunArtifactKind::Table,
        }
    }

    /// When the server recorded the artifact reference.
    #[must_use]
    pub const fn recorded_at(&self) -> DateTime<Utc> {
        match self {
            Self::File { recorded_at, .. } | Self::Table { recorded_at, .. } => *recorded_at,
        }
    }

    /// Whether this is the path's current selection.
    #[must_use]
    pub const fn current(&self) -> bool {
        match self {
            Self::File { current, .. } | Self::Table { current, .. } => *current,
        }
    }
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
    /// When storage recorded the completed object, which can precede the
    /// Run's reference to it.
    pub recorded_at: DateTime<Utc>,
    /// Sequence of the Run operation that bound the file at `output_path`.
    pub run_sequence: i64,
    /// Position within that operation. Of two outputs read for one path, the
    /// one with the greater `(run_sequence, record_ordinal)` is current.
    pub record_ordinal: i64,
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
}

/// One Run in full: its summary, registered Cards, and hardware state.
///
/// Metric history and output artifacts are read as separate bounded pages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunRecord {
    /// The Run's summary fields.
    #[serde(flatten)]
    pub summary: RunSummary,
    /// Exact registered Cards linked to the Run.
    #[serde(default)]
    pub cards: Vec<RunCardAssociation>,
    /// Recorded hardware state.
    #[serde(default)]
    pub hardware: HardwareRecording,
}

/// One bounded page of a tracking read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[schemars(rename = "{T}Page")]
pub struct Page<T> {
    /// The page's items, in the read's order.
    pub items: Vec<T>,
    /// Continuation of the same read; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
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

/// A filter on a Run's registered Cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CardFilter {
    /// Exact registered Model or Data Card.
    pub card: CardRef,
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
    /// Every readable Run, latest ended first.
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
    /// Exact Run-relative path of the one file to read, for a direct link;
    /// it combines with no other filter or paging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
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

impl RunFilesQuery {
    /// Check the read against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when an exact `path` is
    /// malformed or combined with a filter or paging, or the page size is out
    /// of range.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if let Some(path) = &self.path {
            validate_logical_path(path)?;
            let alone = Self {
                path: Some(path.clone()),
                ..Self::default()
            };
            if *self != alone {
                return Err(WyrdError::experiment_invalid_input(
                    "path",
                    "an exact path combines with no filter, cursor or limit",
                ));
            }
        }
        PageRequest {
            cursor: None,
            limit: self.limit,
        }
        .page_size()
        .map(|_| ())
    }
}

/// Request to read selected Runs of one Experiment side by side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CompareRunsRequest {
    /// Exact Experiment version every Run must belong to.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub experiment_uid: CardUid,
    /// Two or three distinct Runs, in the order they are compared.
    pub run_ids: Vec<RunId>,
}

impl CompareRunsRequest {
    /// Check the selection against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the selection does
    /// not hold two or three Runs or repeats one.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if !(MIN_COMPARED_RUNS..=MAX_COMPARED_RUNS).contains(&self.run_ids.len()) {
            return Err(WyrdError::experiment_invalid_input(
                "run_ids",
                format!("a comparison holds {MIN_COMPARED_RUNS} to {MAX_COMPARED_RUNS} Runs"),
            ));
        }
        distinct("run_ids", self.run_ids.iter().map(RunId::as_str))
    }
}

/// One selected Run of a comparison, or why it cannot be compared; one
/// missing Run never fails the others.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ComparedRun {
    /// The Run as recorded.
    Run(Box<RunRecord>),
    /// `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`: the tenant's Experiment has no
    /// such Run.
    Problem(WyrdProblem),
}

/// Selected Runs side by side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct CompareRunsResponse {
    /// One outcome per requested Run, in request order.
    pub runs: Vec<ComparedRun>,
}

/// One metric series of a batched history read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct MetricSeriesRequest {
    /// Run that recorded the series.
    pub run_id: RunId,
    /// Metric name.
    pub name: String,
    /// Continuation a previous page of this series returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Request to read or continue several metric series at once.
///
/// Every series reads in one order. A cursor is interchangeable with the
/// single-series read of the same Run, metric, order and direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct MetricHistoriesRequest {
    /// One to twelve distinct Run and metric pairs.
    pub series: Vec<MetricSeriesRequest>,
    /// Order of every series; accepted order when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<MetricHistoryOrder>,
    /// Direction of the order; ascending when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<SortDirection>,
}

impl MetricHistoriesRequest {
    /// Check the batch against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the batch holds no
    /// series or more than [`MAX_METRIC_SERIES`], repeats a Run and metric
    /// pair, or names a malformed metric.
    pub fn validate(&self) -> Result<(), WyrdError> {
        if !(1..=MAX_METRIC_SERIES).contains(&self.series.len()) {
            return Err(WyrdError::experiment_invalid_input(
                "series",
                format!("a batch holds 1 to {MAX_METRIC_SERIES} series"),
            ));
        }
        for series in &self.series {
            bounded("series.name", &series.name, MAX_NAME_CHARS)?;
        }
        distinct(
            "series",
            self.series
                .iter()
                .map(|series| (series.run_id.as_str(), series.name.as_str())),
        )
    }
}

/// One series of a batched history read, or why it cannot be read; one
/// refused series never fails the others.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MetricSeriesOutcome {
    /// The series' next observations.
    Page(MetricSeriesPage),
    /// The Run does not exist, or the cursor belongs to another series.
    Problem(WyrdProblem),
}

/// Up to [`MAX_PAGE_LIMIT`] observations of one metric series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct MetricSeriesPage {
    /// Observations in the requested order; empty for a metric the Run never
    /// recorded.
    pub points: Vec<MetricPoint>,
    /// Continuation of this series; absent on its last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Pages of several metric series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct MetricHistoriesResponse {
    /// One outcome per requested series, in request order.
    pub series: Vec<MetricSeriesOutcome>,
}

/// Request for one page of a Run's hardware samples.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RunHardwareRequest {
    /// Continuation a previous page returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One recorded hardware sample with its accepted position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct HardwareSample {
    /// Measurement name.
    pub name: String,
    /// Measured value.
    pub value: f64,
    /// When the producer observed the sample.
    pub observed_at: DateTime<Utc>,
    /// Sequence of the Run operation that recorded it.
    pub run_sequence: i64,
    /// Position within that operation.
    pub record_ordinal: i64,
}

/// Request for a Run's current native table outputs: a page in path order, or
/// the one at an exact path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RunTablesRequest {
    /// Exact Run-relative path; excludes `cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Continuation a previous page returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl RunTablesRequest {
    /// Check the read against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the path is malformed
    /// or combined with a cursor.
    pub fn validate(&self) -> Result<(), WyrdError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        validate_logical_path(path)?;
        if self.cursor.is_some() {
            return Err(WyrdError::experiment_invalid_input(
                "path",
                "an exact path combines with no cursor",
            ));
        }
        Ok(())
    }
}

/// One path of a Run whose current output is a native Bifrost table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunTable {
    /// Run-relative logical path.
    pub path: String,
    /// Resolved Bifrost table identity.
    pub table_uid: String,
    /// Resolved Bifrost table name, for display.
    pub table_name: String,
    /// When the server recorded the reference.
    pub recorded_at: DateTime<Utc>,
    /// Sequence of the Run operation that recorded the reference.
    pub run_sequence: i64,
    /// Position within that operation. Of two outputs read for one path, the
    /// one with the greater `(run_sequence, record_ordinal)` is current.
    pub record_ordinal: i64,
}

/// Request to preview the native table a Run currently holds at one path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RunTablePreviewRequest {
    /// Exact Run-relative path.
    pub path: String,
    /// Table identity the caller saw at that path; a path that now holds
    /// another output is refused.
    pub table_uid: String,
}

impl RunTablePreviewRequest {
    /// Check the read against the published contract.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the path or table
    /// identity is malformed.
    pub fn validate(&self) -> Result<(), WyrdError> {
        validate_logical_path(&self.path)?;
        bounded("table_uid", &self.table_uid, MAX_NAME_CHARS)
    }
}

/// One column of a native table preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TablePreviewColumn {
    /// Column name.
    pub name: String,
    /// Arrow type, as displayed.
    pub data_type: String,
    /// Whether the column may hold nulls.
    pub nullable: bool,
}

/// The first rows one Run wrote to a native table output.
///
/// Columns are the author's own, without the identity columns Wyrd manages;
/// a registered table with no rows still names them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct RunTablePreview {
    /// Typed columns in table order.
    pub columns: Vec<TablePreviewColumn>,
    /// Positional rows, at most [`TABLE_PREVIEW_ROWS`].
    #[cfg_attr(feature = "server", schema(value_type = Vec<Vec<Object>>))]
    pub rows: Vec<Vec<serde_json::Value>>,
    /// Whether the Run wrote more rows than these.
    pub truncated: bool,
}

/// Refuse `values` for `field` when one repeats.
fn distinct<T: Ord>(field: &str, values: impl Iterator<Item = T>) -> Result<(), WyrdError> {
    let mut seen = BTreeSet::new();
    for value in values {
        if !seen.insert(value) {
            return Err(WyrdError::experiment_invalid_input(
                field,
                "names one item twice",
            ));
        }
    }
    Ok(())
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
        CompareRunsRequest, Comparison, DescriptionChange, EndRunRequest, ExperimentSource,
        HardwareMeasurement, Metric, MetricHistoriesRequest, MetricSeriesRequest, Parameter,
        RecordArtifact, RecordRunRequest, RunFilesQuery, RunQuery, RunStatus, RunTablesRequest,
    };
    use crate::card::common::ParameterValue;
    use crate::error::WyrdError;
    use crate::ids::CardUid;
    use crate::vala::ids::RunId;

    /// The stable code every refused tracking value carries.
    const INVALID: &str = "WYRD_EXPERIMENT_422_INVALID_INPUT";

    /// Artifact references validate exact kind fields: `file` sets
    /// `storage_path` only, `table` sets `table_uid` and `table_name` only,
    /// and wire decoding rejects cross-kind or missing fields.
    ///
    /// # Panics
    /// Panics when a valid artifact is refused or an invalid one accepted.
    #[test]
    fn artifact_references_validate_exact_kind_fields() {
        let file = RecordArtifact::File {
            path: "plots/roc.png".to_owned(),
            storage_path: "tenants/t/cards/c/files/roc.png".to_owned(),
        };
        let table = RecordArtifact::Table {
            path: "predictions".to_owned(),
            table_uid: "0123".to_owned(),
            table_name: "bifrost.datasets.scores".to_owned(),
        };
        let batch = |artifacts: Vec<RecordArtifact>| RecordRunRequest {
            artifacts,
            ..RecordRunRequest::new(Uuid::now_v7())
        };
        let valid = batch(vec![file, table]);
        assert!(valid.validate().is_ok());
        assert!(!valid.is_empty());
        for bad_wire in [
            serde_json::json!({"path": "plots/roc.png", "kind": "file"}),
            serde_json::json!({"path": "plots/roc.png", "kind": "file", "storage_path": "a", "table_uid": "0123"}),
            serde_json::json!({"path": "predictions", "kind": "table", "storage_path": "a", "table_uid": "0123", "table_name": "bifrost.datasets.scores"}),
            serde_json::json!({"path": "predictions", "kind": "table", "table_name": "bifrost.datasets.scores"}),
            serde_json::json!({"path": "predictions", "kind": "table", "table_uid": "0123"}),
        ] {
            assert!(
                serde_json::from_value::<RecordArtifact>(bad_wire).is_err(),
                "cross-kind or incomplete artifact wire payload is refused at decode"
            );
        }
        for refused in [
            batch(vec![RecordArtifact::File {
                path: "plots/roc.png".to_owned(),
                storage_path: String::new(),
            }]),
            batch(vec![RecordArtifact::Table {
                path: "has space".to_owned(),
                table_uid: "0123".to_owned(),
                table_name: "bifrost.datasets.scores".to_owned(),
            }]),
            batch(vec![RecordArtifact::Table {
                path: "a".repeat(64),
                table_uid: "0123".to_owned(),
                table_name: "bifrost.datasets.scores".to_owned(),
            }]),
        ] {
            assert_eq!(
                refused
                    .validate()
                    .expect_err("an invalid artifact is refused")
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
            name: "cpu.cpu_percent_per_core.0".to_owned(),
            value: 12.5,
            observed_at: Utc::now(),
        };
        assert!(sample.validate().is_ok());
        for refused in [
            HardwareMeasurement {
                value: f64::NAN,
                ..sample.clone()
            },
            HardwareMeasurement {
                name: String::new(),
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
            let artifact = RecordArtifact::File {
                path: path.to_owned(),
                storage_path: "tenants/t/cards/c/files/a".to_owned(),
            };
            assert_eq!(
                artifact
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
        assert!(serde_json::from_str::<RunQuery>("{}").is_ok());
        assert!(
            serde_json::from_str::<RunQuery>(r#"{"include_pending":false}"#).is_err(),
            "include_pending is removed"
        );
        assert!(Comparison::Ne.holds(1.0, 2.0) && !Comparison::Lt.holds(2.0, 1.0));
    }

    /// A comparison takes two or three distinct Runs, a metric batch one to
    /// twelve distinct pairs, and an exact output path nothing beside it.
    ///
    /// # Panics
    /// Panics when a valid selection is refused or an invalid one accepted.
    #[test]
    fn run_selections_are_bounded_distinct_and_unambiguous() {
        let run = |index: usize| RunId::from_string(format!("run-{index}"));
        let compare = |ids: &[usize]| CompareRunsRequest {
            experiment_uid: CardUid::from_uuid(Uuid::now_v7()).expect("a v7 UID"),
            run_ids: ids.iter().map(|index| run(*index)).collect(),
        };
        let refused = |result: Result<(), WyrdError>| {
            assert_eq!(result.expect_err("refused").code(), INVALID);
        };
        compare(&[2, 1]).validate().expect("two Runs");
        compare(&[3, 2, 1]).validate().expect("three Runs");
        for ids in [&[1][..], &[1, 1], &[1, 2, 3, 4]] {
            refused(compare(ids).validate());
        }

        let batch = |pairs: &[(usize, &str)]| MetricHistoriesRequest {
            series: pairs
                .iter()
                .map(|(index, name)| MetricSeriesRequest {
                    run_id: run(*index),
                    name: (*name).to_owned(),
                    cursor: None,
                })
                .collect(),
            order: None,
            direction: None,
        };
        batch(&[(1, "auc"), (2, "auc"), (1, "loss")])
            .validate()
            .expect("distinct pairs");
        refused(batch(&[]).validate());
        refused(batch(&[(1, "auc"), (1, "auc")]).validate());
        refused(batch(&[(1, "")]).validate());
        let many: Vec<_> = (0..13).map(|index| (index, "auc")).collect();
        refused(batch(&many).validate());

        let path = Some("plots/roc.png".to_owned());
        let file = RunFilesQuery {
            path: path.clone(),
            ..RunFilesQuery::default()
        };
        file.validate().expect("one exact file");
        refused(
            RunFilesQuery {
                search: "roc".to_owned(),
                ..file.clone()
            }
            .validate(),
        );
        refused(
            RunFilesQuery {
                limit: Some(1),
                ..file
            }
            .validate(),
        );
        refused(
            RunTablesRequest {
                path,
                cursor: Some("next".to_owned()),
            }
            .validate(),
        );
    }
}
