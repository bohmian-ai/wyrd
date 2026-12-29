//! Routing of what one step attempt publishes.

use std::sync::Arc;

use serde_json::{Value, json};
use vala_verify_eval::BlockError;
use wyrd_spec::error::WyrdError;
use wyrd_spec::verification::PublicationName;
use wyrd_spec::verification::execution::{Producer, PublicationKind};

use crate::progress::HistoryRecording;
use crate::state::RunState;

/// One call asking to publish, as its producer attempt makes it.
#[derive(Debug, Clone)]
pub struct PublishCall {
    /// The call's identity, stable across its replays.
    pub id: String,
    /// The invocation attempt publishing.
    pub producer: Producer,
    /// The logical name to publish under.
    pub name: PublicationName,
}

/// The one source a publication retains.
#[derive(Debug, Clone, PartialEq)]
pub enum PublicationSource {
    /// A `/work` file or directory.
    Path(String),
    /// A JSON value, `null` included.
    Json(Value),
}

impl PublicationSource {
    /// The source a call names, which must be exactly one of `path` and
    /// `value`.
    ///
    /// # Errors
    /// Returns a `publication_source` [`WyrdError::Validation`] for neither
    /// or both.
    pub fn select(path: Option<String>, value: Option<Value>) -> Result<Self, WyrdError> {
        match (path, value) {
            (Some(path), None) => Ok(Self::Path(path)),
            (None, Some(value)) => Ok(Self::Json(value)),
            _ => Err(WyrdError::Validation {
                message: "publish needs exactly one source: a /work `path` or a JSON `value`"
                    .to_owned(),
                details: json!({
                    "rule": "publication_source", "field": "path",
                    "expected": "exactly one of path or value",
                }),
            }),
        }
    }
}

/// How a host retains published content.
///
/// Both operations authorize, bound and store the content the host's own
/// way, then accept it into the `run` they are given, which holds the
/// execution's receipts and budget.
pub trait PublicationHost<W: HistoryRecording> {
    /// The refusal the publishing caller reads.
    type Error;

    /// Retain the `/work` file or directory at `path` as `call`.
    ///
    /// # Errors
    /// Returns the host's refusal; nothing is published.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when freezing the host workspace path or
    /// when the accepted change must start the background flush.
    fn publish_path(
        &self,
        run: &RunState<W>,
        call: &PublishCall,
        path: &str,
    ) -> impl Future<Output = Result<PublicationKind, Self::Error>> + Send;

    /// Retain `value` as `call`.
    ///
    /// # Errors
    /// Returns the host's refusal; nothing is published.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when the change must start the
    /// background flush.
    fn publish_json(
        &self,
        run: &RunState<W>,
        call: &PublishCall,
        value: Value,
    ) -> Result<PublicationKind, Self::Error>;
}

/// One step attempt's right to publish into its own execution.
///
/// It fixes the execution whose receipts and budget a call meets and the
/// attempt a publication is attributed to, so no caller chooses either.
pub struct Publisher<W: HistoryRecording> {
    /// The execution's live state.
    run: Arc<RunState<W>>,
    /// The publishing attempt.
    producer: Producer,
}

impl<W: HistoryRecording> Publisher<W> {
    /// The publisher of attempt `producer` of the execution `run`.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] outside a recorded execution or a
    /// step, neither of which can publish.
    pub fn bind(
        run: Option<&Arc<RunState<W>>>,
        producer: Option<&Producer>,
    ) -> Result<Self, BlockError> {
        let (Some(run), Some(producer)) = (run, producer) else {
            return Err(super::terminal(
                "publish is available only to a step Agent of an execution",
            ));
        };
        Ok(Self {
            run: Arc::clone(run),
            producer: producer.clone(),
        })
    }

    /// Publish `source` under `name` for tool call `id` through `host`, and
    /// return the name back with the accepted kind.
    ///
    /// # Errors
    /// Returns `host`'s refusal; nothing is published.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime when a path publication freezes the
    /// workspace path or when the accepted change must start the background
    /// flush.
    pub async fn publish<H: PublicationHost<W>>(
        &self,
        host: &H,
        id: &str,
        name: PublicationName,
        source: PublicationSource,
    ) -> Result<(PublicationName, PublicationKind), H::Error> {
        let call = PublishCall {
            id: id.to_owned(),
            producer: self.producer.clone(),
            name,
        };
        let kind = match source {
            PublicationSource::Path(path) => host.publish_path(&self.run, &call, &path).await,
            PublicationSource::Json(value) => host.publish_json(&self.run, &call, value),
        }?;
        Ok((call.name, kind))
    }
}
