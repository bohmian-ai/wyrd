//! The file-bound seal every Bifrost Vortex object carries in its keyed
//! metadata segments.
//!
//! It holds the counterparts of the Parquet footer's identity fields
//! (`crate::parquet::footer`): the exact schema fingerprint, the committed
//! object identity and the tenant, plus a recovery stage's member facts, which
//! a Parquet run's footer carries too. A Vortex `DType` cannot carry Arrow
//! field metadata, so the [`KEY_SCHEMA`] segment holds the original Arrow
//! schema as one IPC Schema message, as a Parquet footer embeds its Arrow
//! schema. The fingerprint, object identity, tenant and member facts sit in
//! one JSON document under [`KEY_IDENTITY`]; the [`KEY_TENANT`] segment keeps
//! the Parquet footer's tenant spelling, so the per-file tenant proof is the
//! same check in either format.
//!
//! A query open proves only the tenant segment and decodes the schema, as a
//! Parquet scan proves only its footer tenant; the object identity and schema
//! are compared at writing and promotion.

use std::sync::Arc;

use arrow::datatypes::{Schema, SchemaRef};
use arrow::ipc::writer::{DictionaryTracker, IpcDataGenerator, IpcWriteOptions};
use serde::{Deserialize, Serialize};
use vortex::buffer::ByteBuffer;
use vortex::file::VortexFile;
use wyrd_spec::DataTenantId;

use super::hll::{KEY_COL_STATS_DIR, decode_stats_dir_v2};
use super::{VortexCompressionPreset, VortexFormatError};
use crate::parquet::footer::schema_fingerprint;

/// Metadata key carrying the tenant whose authenticated binding wrote the
/// object, spelled and valued exactly as the Parquet footer's tenant field.
pub const KEY_TENANT: &str = crate::parquet::footer::KEY_TENANT;
/// Metadata key carrying the original Arrow schema as one IPC Schema message.
pub const KEY_SCHEMA: &str = "wyrd.bifrost.schema.v1";
/// Metadata key carrying the deterministic JSON [`VortexFileIdentityV1`].
pub const KEY_IDENTITY: &str = "wyrd.bifrost.identity.v1";

/// Facts a Scribe recovery stage records about the claim member it holds.
///
/// Opaque to the format owner: Scribe encodes and decodes the value, and the
/// seal only carries it under the identity digest so it cannot be edited apart
/// from the file it describes.
pub type StagedMemberFacts = String;

/// The identity document stored under [`KEY_IDENTITY`]: the Parquet footer
/// identity's three fields and a recovery stage's member facts.
///
/// Deserialization accepts exactly these fields: an unknown or duplicated
/// field, trailing bytes or a wrong type refuses the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VortexFileIdentityV1 {
    /// Tenant whose authenticated binding wrote the object.
    pub tenant: String,
    /// Committed object identity the object was written for.
    pub object_identity: String,
    /// Lowercase hex of the exact schema fingerprint of the original schema.
    pub schema_fingerprint: String,
    /// Scribe's staged-member facts, present only on a recovery stage run.
    pub staged_member: Option<StagedMemberFacts>,
    /// Writer compression preset recorded when this object was sealed.
    pub compression_preset: VortexCompressionPreset,
}

/// Why an opened file's seal was refused.
#[derive(Debug, thiserror::Error)]
pub enum SealRefusal {
    /// The file does not prove the reading tenant: its tenant segment is
    /// missing or names another tenant.
    #[error("Bifrost Vortex seal does not prove the reading tenant: {0}")]
    Tenant(String),
    /// The file's schema, identity or column statistics segment is missing, or
    /// its schema or identity is malformed.
    #[error("Bifrost Vortex seal is invalid: {0}")]
    Invalid(String),
}

/// One file's seal: its identity document, original schema and IPC bytes.
#[derive(Debug, Clone)]
pub struct VortexSeal {
    /// The identity document.
    identity: VortexFileIdentityV1,
    /// The original Arrow schema, field metadata included.
    schema: SchemaRef,
    /// The exact IPC Schema message stored under [`KEY_SCHEMA`].
    schema_ipc: ByteBuffer,
    /// Encoded per-column statistics directory (`wyrd.col_stats_dir.v2`).
    col_stats: ByteBuffer,
}

impl VortexSeal {
    /// Seals `schema` for `object_identity`, written by `tenant` with
    /// `compression_preset`, carrying the compact `wyrd.col_stats_dir.v2`
    /// directory (per-field HLL-10 register segments live in `wyrd.ndv.v1`
    /// layout segments so Postscript metadata stays bounded at 4 segments for
    /// arbitrarily wide schemas).
    #[must_use]
    pub fn new(
        schema: &SchemaRef,
        object_identity: String,
        tenant: DataTenantId,
        staged_member: Option<StagedMemberFacts>,
        compression_preset: VortexCompressionPreset,
        col_stats_dir: ByteBuffer,
    ) -> Self {
        let schema_ipc = ByteBuffer::from(
            IpcDataGenerator::default()
                .schema_to_bytes_with_dictionary_tracker(
                    schema,
                    &mut DictionaryTracker::new(false),
                    &IpcWriteOptions::default(),
                )
                .ipc_message,
        );
        Self {
            identity: VortexFileIdentityV1 {
                tenant: tenant.to_string(),
                object_identity,
                schema_fingerprint: hex::encode(schema_fingerprint(schema).0),
                staged_member,
                compression_preset,
            },
            schema: Arc::clone(schema),
            schema_ipc,
            col_stats: col_stats_dir,
        }
    }

    /// The 3 static keyed metadata segments (`KEY_TENANT`, `KEY_SCHEMA`,
    /// `KEY_IDENTITY`) known before the column layout streams finish.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the identity cannot be encoded.
    pub(crate) fn static_segments(&self) -> Result<Vec<(String, ByteBuffer)>, VortexFormatError> {
        let identity = serde_json::to_vec(&self.identity)
            .map_err(|error| VortexFormatError::Seal(error.to_string()))?;
        Ok(vec![
            (
                KEY_TENANT.to_owned(),
                ByteBuffer::copy_from(self.identity.tenant.as_bytes()),
            ),
            (KEY_SCHEMA.to_owned(), self.schema_ipc.clone()),
            (KEY_IDENTITY.to_owned(), ByteBuffer::from(identity)),
        ])
    }

    /// The 4 keyed metadata segments a writer stores with the file
    /// (`KEY_TENANT`, `KEY_SCHEMA`, `KEY_IDENTITY`, `KEY_COL_STATS_DIR`).
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the identity cannot be encoded.
    pub fn segments(&self) -> Result<Vec<(String, ByteBuffer)>, VortexFormatError> {
        let mut out = self.static_segments()?;
        out.push((KEY_COL_STATS_DIR.to_owned(), self.col_stats.clone()));
        Ok(out)
    }

    /// Replaces the column statistics directory segment once deferred parallel
    /// column encoding completes.
    pub(crate) fn set_col_stats(&mut self, col_stats: ByteBuffer) {
        self.col_stats = col_stats;
    }

    /// The identity document.
    #[must_use]
    pub fn identity(&self) -> &VortexFileIdentityV1 {
        &self.identity
    }

    /// The original Arrow schema the file was written against.
    #[must_use]
    pub fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// Proves `file`'s tenant for a read by `tenant` and decodes the original
    /// Arrow schema from its metadata segments.
    ///
    /// This is the whole per-open check, as a Parquet scan proves only its
    /// footer tenant; the object identity and schema are compared where
    /// Parquet compares them, at writing ([`Self::verify`]) and promotion. Nothing is decoded
    /// from a data segment.
    ///
    /// # Errors
    ///
    /// Returns [`SealRefusal::Tenant`] when the tenant segment is missing or
    /// names another tenant, and [`SealRefusal::Invalid`] when the schema
    /// segment is missing or malformed.
    pub fn read_schema(file: &VortexFile, tenant: DataTenantId) -> Result<Schema, SealRefusal> {
        let tenant_segment = file
            .metadata_segment(KEY_TENANT)
            .ok_or_else(|| SealRefusal::Tenant("the tenant segment is missing".to_owned()))?;
        if tenant_segment.as_slice() != tenant.to_string().as_bytes() {
            return Err(SealRefusal::Tenant(
                "the tenant segment names another tenant".to_owned(),
            ));
        }
        let schema_ipc = file
            .metadata_segment(KEY_SCHEMA)
            .ok_or_else(|| SealRefusal::Invalid("the schema segment is missing".to_owned()))?;
        arrow::ipc::convert::try_schema_from_flatbuffer_bytes(schema_ipc.as_slice()).map_err(
            |error| SealRefusal::Invalid(format!("the schema segment is malformed: {error}")),
        )
    }

    /// Reads the seal of `file`, opened with its metadata segments, for a
    /// read by `tenant`: [`Self::read_schema`] plus the identity document and
    /// the column statistics segment.
    ///
    /// # Errors
    ///
    /// As [`Self::read_schema`], and [`SealRefusal::Invalid`] when the
    /// identity segment is missing or malformed or the column statistics
    /// segment is missing.
    pub fn read(file: &VortexFile, tenant: DataTenantId) -> Result<Self, SealRefusal> {
        let schema = Self::read_schema(file, tenant)?;
        let identity: VortexFileIdentityV1 = serde_json::from_slice(
            file.metadata_segment(KEY_IDENTITY)
                .ok_or_else(|| SealRefusal::Invalid("the identity segment is missing".to_owned()))?
                .as_slice(),
        )
        .map_err(|error| SealRefusal::Invalid(format!("the identity is malformed: {error}")))?;
        let schema_ipc = file
            .metadata_segment(KEY_SCHEMA)
            .ok_or_else(|| SealRefusal::Invalid("the schema segment is missing".to_owned()))?
            .clone();
        let col_stats = file
            .metadata_segment(KEY_COL_STATS_DIR)
            .ok_or_else(|| {
                SealRefusal::Invalid(
                    "the column statistics directory segment is missing".to_owned(),
                )
            })?
            .clone();
        let entries = decode_stats_dir_v2(col_stats.as_slice()).ok_or_else(|| {
            SealRefusal::Invalid("the column statistics directory segment is malformed".to_owned())
        })?;
        let expected_rows = file.footer().row_count();
        if !entries
            .iter()
            .all(|entry| entry.summary.total_rows == expected_rows)
        {
            return Err(SealRefusal::Invalid(
                "the column statistics directory row counts do not match the footer".to_owned(),
            ));
        }
        Ok(Self {
            identity,
            schema: Arc::new(schema),
            schema_ipc,
            col_stats,
        })
    }

    /// Reads the seal of `file` for the tenant the file itself names.
    ///
    /// For a reader that has no tenant of its own to prove: Scribe recovery
    /// before it reads a run, and Forge promotion, which proves an object
    /// against its evidence rather than its tenant, as it does for Parquet.
    ///
    /// # Errors
    ///
    /// As [`Self::read`], and [`SealRefusal::Tenant`] when the file names no
    /// tenant.
    pub fn read_own(file: &VortexFile) -> Result<Self, SealRefusal> {
        let tenant = file
            .metadata_segment(KEY_TENANT)
            .and_then(|segment| std::str::from_utf8(segment.as_slice()).ok()?.parse().ok())
            .ok_or_else(|| SealRefusal::Tenant("the tenant segment is missing".to_owned()))?;
        Self::read(file, tenant)
    }

    /// Checks that this seal binds `object_identity` and `schema`, as the
    /// Parquet footer identity's `verify` does.
    ///
    /// This is the comparison a writer re-inspecting its own object applies
    /// after [`Self::read`] has proved the tenant.
    ///
    /// # Errors
    ///
    /// Returns [`SealRefusal::Invalid`] naming the first fact that differs:
    /// object identity or schema.
    pub fn verify(&self, object_identity: &str, schema: &Schema) -> Result<(), SealRefusal> {
        let facts = [
            (
                "object identity",
                self.identity.object_identity == object_identity,
            ),
            (
                "schema",
                self.identity.schema_fingerprint == hex::encode(schema_fingerprint(schema).0),
            ),
        ];
        match facts.into_iter().find(|(_, same)| !same) {
            Some((fact, _)) => Err(SealRefusal::Invalid(format!(
                "the seal names another {fact}"
            ))),
            None => Ok(()),
        }
    }
}
