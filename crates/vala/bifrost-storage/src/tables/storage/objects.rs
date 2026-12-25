//! `bifrost.storage.objects` — the physical object inventory.
//!
//! Owns the table's authored schema and physical layout and re-exports the
//! spec's closed `origin` and `state` vocabularies; the server stages its
//! rows through Scribe and reads them back for File reuse and usage.

use arrow::datatypes::Field;

use crate::tables::fields::{int64, ts_us_utc, utf8};
use crate::tables::{DomainTable, attributed_layout, daily_layout, with_shared_dimensions};
use wyrd_spec::vala::api::PhysicalLayoutWire;

/// `bifrost.storage.objects` — one row per confirmed physical object effect.
///
/// The shared storage boundary (`wyrd_storage::RecordedObjectStore`) writes
/// one row each time a backend confirms a managed object written or deleted;
/// a failed or uncertain operation writes none. `storage_path` and `backend`
/// identify the physical object, and readers keep one object per path, so a
/// replayed effect records the same path again. `upload_id` is the upload
/// session or server identity that produced it. `sha256` is the declared
/// SHA-256 as lowercase hex, null when the writer supplied none; it is the
/// declared digest, not an independently certified one. `size_bytes` is the
/// stored length, zero for a deletion; `content_type` and `sse_marker` are
/// the writer's metadata. `origin` is a [`ObjectOrigin`] spelling derived
/// from the trusted object path and grants nothing; the two Bifrost origins
/// cover every tenant table's data and metadata files except this table's
/// own. The shared `subject_card_uid` and `relative_path` are the exact Card
/// binding, null for an object no Card owns. `state` is a [`ObjectState`]
/// spelling; only a Card's deletion deletes its objects, so a `deleted` row
/// bound to a Card dominates every completion row of that Card, earlier or
/// replayed later, and the Card deletion also records one such row at its
/// envelope path. `intake_id` is the stable identity of the object's one
/// logical intake, set only by the writer that accepted its bytes; object
/// content is never ingress, and storage accounting reads each physical
/// object's latest recorded state. `recorded_at`
/// is the confirmed-effect instant, preserved by a replayed intake.
/// `began_at` is an instant before which the mutation cannot have happened and
/// `recorder_id` the server incarnation whose clock stamped both, nil for the
/// database's, which together tell whether two effects on one object have a
/// provable order. Only the
/// server writes the table; Gate refuses public appends.
pub struct ObjectsTable;

/// The `intake_id` column: the object's stable logical intake identity, null
/// on any row that does not record new intake.
pub const INTAKE_ID: &str = "intake_id";

pub use wyrd_spec::storage::{ObjectOrigin, ObjectState};

impl DomainTable for ObjectsTable {
    /// Lives in `bifrost.storage`, the namespace the catalog registers it under.
    const NAMESPACE: &'static str = "storage";
    /// Table segment of the fixed `bifrost.storage.objects` FQN.
    const NAME: &'static str = "objects";

    /// Authored columns in order; managed correlation and system columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8("storage_path", false),
            utf8("upload_id", true),
            utf8("backend", false),
            utf8("sha256", true),
            int64("size_bytes", false),
            utf8("content_type", true),
            utf8("sse_marker", true),
            utf8("origin", false),
            utf8("relative_path", true),
            utf8("state", false),
            utf8(INTAKE_ID, true),
            ts_us_utc("recorded_at", false),
            utf8("recorder_id", false),
            ts_us_utc("began_at", false),
        ])
    }

    /// Daily partitions on `recorded_at`, attribution-sorted, Bloom-pruned on
    /// the shared attribution set, whose `subject_card_uid` is the Card
    /// binding, and the storage identity and declared digest a lookup selects
    /// by.
    fn physical_layout() -> PhysicalLayoutWire {
        attributed_layout(daily_layout, "recorded_at", &["storage_path", "sha256"])
    }
}
