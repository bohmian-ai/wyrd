//! `bifrost.verification.execution_history` — the private immutable history
//! of every Verifier execution, one row per stored frame.
//!
//! Owns the table's authored schema and physical layout only. Vala frames,
//! digests and selects the history; the server stores each frame through
//! Scribe under the identity the frame derives from its content.

use arrow::datatypes::{DataType, Field};

use crate::tables::fields::{int64, ts_us_utc, utf8};
use crate::tables::{DomainTable, PayloadClass, daily_layout, sort_asc, with_shared_dimensions};
use wyrd_spec::vala::api::PhysicalLayoutWire;

/// `bifrost.verification.execution_history` — one row per frame of one
/// revision of an execution's history, and one per recorded GitHub delivery.
///
/// `kind` names the record a frame belongs to: `input` for revision zero and
/// `progress` for every later one. `format`, `sequence`, `digest`,
/// `predecessor_digest`, `input_digest`, `facts`, `ordinal` and `frames` are
/// the header every frame repeats, digests as lowercase hex, and [`DATA`] the
/// frame's bytes. The input has neither a predecessor nor an input digest.
///
/// A stored row is only a candidate. The execution's queue row selects one
/// revision by number and digest, so duplicate frames and sibling revisions
/// are expected and no row proves by itself that it was ever selected.
/// `admission_at` is fixed for all of an execution's rows, which keeps them
/// in one partition whatever day they are written on.
///
/// A `github_delivery` or `github_delivery_cancelled` row is one delivery
/// outcome and no revision: a single frame at the pair it presented, or, for
/// an execution that selected none, at revision zero under its reservation's
/// digest. It is never part of a selected history.
///
/// The managed `subject_card_uid` and the shared subject dimensions name the
/// execution's trusted parent, without which no principal reads a row. The
/// frame bytes also need the elevated payload permission.
pub struct ExecutionHistoryTable;

/// Binary column holding one frame's bytes, in the form Iceberg reads.
pub const DATA: &str = "data";

impl DomainTable for ExecutionHistoryTable {
    /// Lives in `bifrost.verification`, the namespace the catalog registers it under.
    const NAMESPACE: &'static str = "verification";
    /// Table segment of the fixed `bifrost.verification.execution_history` FQN.
    const NAME: &'static str = "execution_history";
    /// Inputs and results make projecting the frame bytes require the
    /// elevated payload permission.
    const PAYLOAD_CLASS: PayloadClass = PayloadClass::Sensitive;
    /// The frame bytes, gated behind the elevated payload permission.
    const SENSITIVE_PAYLOAD_COLUMNS: &'static [&'static str] = &[DATA];

    /// Authored columns in order; managed correlation and system columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8("execution_id", false),
            ts_us_utc("admission_at", false),
            utf8("kind", false),
            int64("format", false),
            int64("sequence", false),
            utf8("digest", false),
            utf8("predecessor_digest", true),
            utf8("input_digest", true),
            int64("facts", false),
            int64("ordinal", false),
            int64("frames", false),
            Field::new(DATA, DataType::LargeBinary, false),
        ])
    }

    /// Daily partitions on `admission_at`, clustered by execution and
    /// sequence, Bloom-pruned on the execution a claim resumes.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            "admission_at",
            vec![sort_asc("execution_id"), sort_asc("sequence")],
            &["execution_id"],
        )
    }
}
