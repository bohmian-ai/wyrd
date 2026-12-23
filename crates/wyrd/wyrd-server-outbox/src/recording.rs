//! Test-only recording [`Scribe`] and [`TableGate`] for verifying staged
//! outbox batches, audit decisions, and gateway capture frames without a full
//! Scribe runtime.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use arrow::array::{Array as _, AsArray as _, RecordBatch};
use arrow::ipc::reader::StreamReader;
use bifrost_oracle::catalog::{TableRef, TableUid};
use bifrost_oracle::contracts::{
    FrameAdmission, IngressPayload, Scribe, ScribeError, ScribeIngressFrame, StampedAttribution,
};
use bifrost_oracle::tables::gateway::{REQUEST_PAYLOAD, RESPONSE_PAYLOAD};
use bytes::Bytes;
use wyrd_queue::variant::variant_cell_to_json;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::ids::CardUid;
use wyrd_spec::vala::{ACT_PRINCIPAL_ID, SUB_PRINCIPAL_ID};

use crate::scribe_outbox::{ScribeTable, payload_ipc};

/// One authorization decision the recording Scribe acknowledged on
/// `bifrost.system.audit_log`, decoded from its frame for content checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditDecision {
    /// Tenant whose audit history the decision was written to.
    pub tenant: DataTenantId,
    /// Request the decision was taken in.
    pub request_id: String,
    /// Audited operation.
    pub operation: String,
    /// Resource the decision was taken on.
    pub resource: String,
    /// Principal the decision was taken for; the platform audit principal
    /// when none resolved.
    pub sub_principal_id: uuid::Uuid,
    /// Stable snake-case kind tag of the subject.
    pub sub_principal_kind: String,
    /// Principal that performed the decided operation.
    pub act_principal_id: uuid::Uuid,
    /// Permission the decision evaluated.
    pub permission: String,
    /// `allowed` or `denied`.
    pub outcome: String,
    /// Credential the principal authenticated with, when recorded.
    pub credential_id: Option<uuid::Uuid>,
    /// Canonical JSON detail, when recorded.
    pub detail: Option<serde_json::Value>,
}

/// One frame the recording Scribe acknowledged.
#[derive(Debug, Clone)]
pub struct Received {
    /// Authenticated tenant of the frame.
    pub tenant: DataTenantId,
    /// Transport principal the frame was submitted under.
    pub principal: PrincipalId,
    /// Subject and actor pair Scribe stamps on each of the frame's rows,
    /// in row order: the frame's one pair, or each row's own.
    pub pairs: Vec<Attribution>,
    /// Card UIDs Scribe authorizes `card_uid` against: the frame's
    /// attributed UIDs when it carries them, otherwise its principal's
    /// signed scope.
    pub card_scope: Vec<CardUid>,
    /// Fully qualified destination table.
    pub table: String,
    /// Rows the frame carries.
    pub rows: usize,
    /// The frame's rows as one IPC stream: the stream it carried, or its
    /// canonical batches encoded.
    pub ipc: Bytes,
    /// Whether the frame carried canonical batches rather than an IPC
    /// stream for Scribe to decode.
    pub canonical: bool,
    /// Batch identity the frame was submitted under.
    pub batch_id: uuid::Uuid,
}

impl Received {
    /// Records `frame`'s attribution with its decoded `rows` and `ipc`.
    fn new(frame: &ScribeIngressFrame, rows: usize, ipc: Bytes) -> Self {
        Self {
            tenant: frame.authenticated_tenant,
            principal: frame.principal.id,
            pairs: Self::pairs(frame.attribution, rows, &ipc),
            card_scope: frame
                .attributed_cards
                .clone()
                .or_else(|| frame.principal.card_scope().map(<[_]>::to_vec))
                .unwrap_or_default(),
            table: frame.table.fqn(),
            rows,
            ipc,
            canonical: matches!(frame.payload, IngressPayload::Canonical(_)),
            batch_id: frame.batch_id,
        }
    }

    /// The pair Scribe stamps on each of `rows` rows of `ipc` under
    /// `attribution`.
    ///
    /// # Panics
    ///
    /// Panics when a row-attributed stream does not decode or a row's
    /// subject or actor is missing or not a principal id.
    fn pairs(attribution: StampedAttribution, rows: usize, ipc: &Bytes) -> Vec<Attribution> {
        let StampedAttribution::Frame(pair) = attribution else {
            return StreamReader::try_new(std::io::Cursor::new(ipc.clone()), None)
                .expect("the row-attributed stream opens")
                .flat_map(|batch| {
                    let batch = batch.expect("the row-attributed batch decodes");
                    let column = |name: &str| {
                        batch
                            .column_by_name(name)
                            .and_then(|column| column.as_string_opt::<i32>())
                            .expect("each row carries its principal")
                            .iter()
                            .map(|id| {
                                id.and_then(|id| id.parse::<PrincipalId>().ok())
                                    .expect("a row's principal is a principal id")
                            })
                            .collect::<Vec<_>>()
                    };
                    column(SUB_PRINCIPAL_ID)
                        .into_iter()
                        .zip(column(ACT_PRINCIPAL_ID))
                        .map(|(sub, act)| Attribution::new(sub, act))
                        .collect::<Vec<_>>()
                })
                .collect();
        };
        vec![pair; rows]
    }
}

/// Scribe that records every capture or result submission and
/// acknowledged frame, refusing as scripted, and decodes every audit
/// frame it acknowledges.
///
/// Audit frames share the process Scribe outbox with capture, so they are
/// acknowledged outside the refusal script and the capture record: a
/// capture assertion counts only what capture submitted, an audit content
/// assertion reads [`Self::audit_decisions`], and an audit framing
/// assertion reads [`Self::audit_frames`].
#[derive(Default)]
pub struct RecordingScribe {
    /// Frames acknowledged, in arrival order.
    received: Mutex<Vec<Received>>,
    /// Answers to the next submissions, in order: a refusal, or `None`
    /// to acknowledge.
    refusals: Mutex<VecDeque<Option<ScribeError>>>,
    /// Batch id of every submission seen, acknowledged or not, in order.
    submitted: Mutex<Vec<uuid::Uuid>>,
    /// Audit decisions acknowledged, in arrival order.
    audit: Mutex<Vec<AuditDecision>>,
    /// Audit frames acknowledged, in arrival order.
    audit_frames: Mutex<Vec<Received>>,
}

impl RecordingScribe {
    /// Every acknowledged `bifrost.system.audit_log` row, in arrival order.
    ///
    /// Settles nothing itself: settle the outbox first, after which every
    /// staged decision is here.
    ///
    /// # Panics
    ///
    /// Panics when the audit lock is poisoned.
    #[must_use]
    pub fn audit_decisions(&self) -> Vec<AuditDecision> {
        self.audit.lock().expect("audit").clone()
    }

    /// Every acknowledged `bifrost.system.audit_log` frame, in arrival order.
    ///
    /// Settles nothing itself: settle the outbox first.
    ///
    /// # Panics
    ///
    /// Panics when the audit frame lock is poisoned.
    #[must_use]
    pub fn audit_frames(&self) -> Vec<Received> {
        self.audit_frames.lock().expect("audit frames").clone()
    }

    /// Refuses the next unscripted submission with `error`.
    ///
    /// # Panics
    ///
    /// Panics when the refusal script lock is poisoned.
    pub fn refuse_next(&self, error: ScribeError) {
        self.refusals
            .lock()
            .expect("refusals")
            .push_back(Some(error));
    }

    /// Acknowledges the next unscripted submission, so a refusal
    /// scripted after it meets a later one.
    ///
    /// # Panics
    ///
    /// Panics when the refusal script lock is poisoned.
    pub fn accept_next(&self) {
        self.refusals.lock().expect("refusals").push_back(None);
    }

    /// Frames acknowledged so far.
    ///
    /// # Panics
    ///
    /// Panics when the received lock is poisoned.
    #[must_use]
    pub fn received(&self) -> Vec<Received> {
        self.received.lock().expect("received").clone()
    }

    /// Submissions seen so far, acknowledged or not.
    ///
    /// # Panics
    ///
    /// Panics when the submission lock is poisoned.
    #[must_use]
    pub fn attempts(&self) -> usize {
        self.submitted().len()
    }

    /// Batch id of every submission seen so far, in order.
    ///
    /// # Panics
    ///
    /// Panics when the submission lock is poisoned.
    #[must_use]
    pub fn submitted(&self) -> Vec<uuid::Uuid> {
        self.submitted.lock().expect("submitted").clone()
    }

    /// Rows across every acknowledged frame.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.received().iter().map(|frame| frame.rows).sum()
    }

    /// Every acknowledged `bifrost.gateway.calls` row as a JSON object of
    /// its scalar columns, in arrival order; the Variant payload columns
    /// are omitted.
    ///
    /// A call's usage, cost, and pricing live only on this row and its
    /// attempt spans, so this is how a test reads what a call accounted.
    ///
    /// # Panics
    ///
    /// Panics when a call frame is not one readable Arrow IPC stream or
    /// its scalar columns cannot be written as JSON.
    #[must_use]
    pub fn calls(&self) -> Vec<serde_json::Map<String, serde_json::Value>> {
        let mut writer = arrow::json::ArrayWriter::new(Vec::new());
        for frame in self
            .received()
            .iter()
            .filter(|frame| frame.table == ScribeTable::Calls.fqn())
        {
            for batch in StreamReader::try_new(std::io::Cursor::new(frame.ipc.clone()), None)
                .expect("the call stream opens")
            {
                let batch = batch.expect("the call batch decodes");
                let scalars = batch
                    .schema()
                    .fields()
                    .iter()
                    .enumerate()
                    .filter(|(_, field)| {
                        !matches!(field.name().as_str(), REQUEST_PAYLOAD | RESPONSE_PAYLOAD)
                    })
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                writer
                    .write(&batch.project(&scalars).expect("scalar columns project"))
                    .expect("the call row writes as JSON");
            }
        }
        writer.finish().expect("the call rows finish");
        let json = writer.into_inner();
        if json.is_empty() {
            return Vec::new();
        }
        serde_json::from_slice(&json).expect("call rows are JSON objects")
    }

    /// Every acknowledged IPC stream as lossy text, for content checks.
    #[must_use]
    pub fn published(&self) -> String {
        self.received()
            .iter()
            .map(|frame| String::from_utf8_lossy(&frame.ipc).into_owned())
            .collect()
    }

    /// Decodes and records every decision of one audit `frame`, then
    /// acknowledges it.
    ///
    /// # Panics
    ///
    /// Panics when the frame does not hold the audit content columns or
    /// the audit lock is poisoned.
    fn acknowledge_audit(&self, frame: &ScribeIngressFrame) -> FrameAdmission {
        let ipc = &payload_ipc(&frame.payload);
        let decisions: Vec<AuditDecision> =
            StreamReader::try_new(std::io::Cursor::new(ipc.clone()), None)
                .expect("the audit stream opens")
                .flat_map(|batch| {
                    decode_audit(
                        frame.authenticated_tenant,
                        &batch.expect("the audit batch decodes"),
                    )
                })
                .collect();
        let rows = decisions.len();
        self.audit_frames
            .lock()
            .expect("audit frames")
            .push(Received::new(frame, rows, ipc.clone()));
        self.audit.lock().expect("audit").extend(decisions);
        let rows = u64::try_from(rows).unwrap_or(u64::MAX);
        FrameAdmission {
            batch_id: frame.batch_id,
            rows_accepted: rows,
            receipt_micros: 0,
            first_commit: true,
        }
    }
}

/// Decodes every row of one `bifrost.system.audit_log` batch for `tenant`.
///
/// # Panics
///
/// Panics when a content column is missing, a text column is not text,
/// `detail` is not a Variant, or a value is not parseable.
fn decode_audit(tenant: DataTenantId, batch: &RecordBatch) -> Vec<AuditDecision> {
    let text = |name: &str, row: usize| {
        let values = batch
            .column_by_name(name)
            .unwrap_or_else(|| panic!("audit column {name}"))
            .as_string::<i32>();
        values.is_valid(row).then(|| values.value(row).to_owned())
    };
    let uuid = |value: String| uuid::Uuid::parse_str(&value).expect("audit id is a uuid");
    let detail = batch.column_by_name("detail").expect("audit column detail");
    (0..batch.num_rows())
        .map(|row| {
            let required = |name: &str| text(name, row).unwrap_or_else(|| panic!("{name}"));
            AuditDecision {
                tenant,
                request_id: required("wyrd_request_id"),
                operation: required("operation"),
                resource: required("resource"),
                sub_principal_id: uuid(required("sub_principal_id")),
                sub_principal_kind: required("sub_principal_kind"),
                act_principal_id: uuid(required("act_principal_id")),
                permission: required("permission"),
                outcome: required("outcome"),
                credential_id: text("credential_id", row).map(uuid),
                detail: detail.is_valid(row).then(|| {
                    variant_cell_to_json(detail.as_ref(), row).expect("detail is a Variant")
                }),
            }
        })
        .collect()
}

#[async_trait::async_trait]
impl Scribe for RecordingScribe {
    /// Records the submission, then refuses as scripted or records
    /// `frame` and acknowledges it.
    ///
    /// # Errors
    ///
    /// Returns the next scripted refusal.
    ///
    /// # Panics
    ///
    /// Panics when the frame's rows do not encode and decode or a lock
    /// is poisoned.
    async fn ingest_frame(&self, frame: ScribeIngressFrame) -> Result<FrameAdmission, ScribeError> {
        if frame.table.fqn() == ScribeTable::AuditLog.fqn() {
            return Ok(self.acknowledge_audit(&frame));
        }
        self.submitted
            .lock()
            .expect("submitted")
            .push(frame.batch_id);
        if let Some(Some(error)) = self.refusals.lock().expect("refusals").pop_front() {
            return Err(error);
        }
        let ipc = payload_ipc(&frame.payload);
        let rows = StreamReader::try_new(std::io::Cursor::new(ipc.clone()), None)
            .expect("the capture stream opens")
            .map(|batch| batch.expect("the capture batch decodes").num_rows())
            .sum::<usize>();
        self.received
            .lock()
            .expect("received")
            .push(Received::new(&frame, rows, ipc));
        Ok(FrameAdmission {
            batch_id: frame.batch_id,
            rows_accepted: u64::try_from(rows).unwrap_or(u64::MAX),
            receipt_micros: 0,
            first_commit: true,
        })
    }

    /// Capture never resolves a table, so this always refuses.
    ///
    /// # Errors
    ///
    /// Always returns [`ScribeError::Internal`].
    async fn resolve_write_table(
        &self,
        _tenant: DataTenantId,
        _table: &TableRef,
    ) -> Result<TableUid, ScribeError> {
        Err(ScribeError::Internal {
            detail: "the recording Scribe resolves no table".to_owned(),
        })
    }
}

/// A Scribe that admits every frame through `inner`, holding each frame
/// bound for `table` until `release` has a permit.
pub struct TableGate {
    /// Records every admitted frame and answers scripted refusals.
    pub inner: Arc<RecordingScribe>,
    /// The destination whose frames are held.
    pub table: ScribeTable,
    /// Permits the held frames wait for.
    pub release: tokio::sync::Semaphore,
    /// Signalled when a held frame arrives.
    pub arrived: tokio::sync::Notify,
}

impl TableGate {
    /// Holds every frame bound for `table`.
    #[must_use]
    pub fn new(table: ScribeTable) -> Self {
        Self {
            inner: Arc::default(),
            table,
            release: tokio::sync::Semaphore::new(0),
            arrived: tokio::sync::Notify::new(),
        }
    }
}

#[async_trait::async_trait]
impl Scribe for TableGate {
    /// Always ready.
    fn is_ready(&self) -> bool {
        true
    }

    /// Admits `frame` through the recording Scribe, after a release
    /// permit when it is bound for the held table.
    ///
    /// # Errors
    ///
    /// Returns the recording Scribe's scripted refusal.
    ///
    /// # Panics
    ///
    /// Panics when the release semaphore is closed while a held frame
    /// waits.
    async fn ingest_frame(&self, frame: ScribeIngressFrame) -> Result<FrameAdmission, ScribeError> {
        if frame.table.fqn() == self.table.fqn() {
            self.arrived.notify_one();
            self.release
                .acquire()
                .await
                .expect("the release stays open")
                .forget();
        }
        self.inner.ingest_frame(frame).await
    }

    /// Resolves through the recording Scribe.
    ///
    /// # Errors
    ///
    /// Returns the recording Scribe's resolution error.
    async fn resolve_write_table(
        &self,
        tenant: DataTenantId,
        table: &TableRef,
    ) -> Result<TableUid, ScribeError> {
        self.inner.resolve_write_table(tenant, table).await
    }
}
