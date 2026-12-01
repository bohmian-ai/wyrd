//! The file-bound seal every Bifrost Vortex object carries in its keyed
//! metadata segments.
//!
//! A Vortex `DType` cannot carry Arrow field metadata, so Iceberg field IDs,
//! the Variant extension and the exact Arrow types would be lost on a plain
//! read. The seal keeps them: the [`KEY_SCHEMA`] segment holds the original
//! Arrow schema as one IPC Schema message, and the [`KEY_IDENTITY`] segment
//! binds that message's SHA-256, the exact schema fingerprint, the tenant, the
//! writer recipe and the immutable writing facts of [`SealedObjectV1`] in one
//! deterministic JSON document. The [`KEY_TENANT`] segment keeps the Parquet footer's tenant
//! spelling, so the per-file tenant proof is the same check in either format.
//!
//! This is a record of writing facts, not a signature: a query open proves
//! only the tenant segment and decodes the schema, as a Parquet scan proves
//! only its footer tenant; the facts are compared at writing and promotion.
//! The whole-object digest stays with the sink and file list, because a
//! file cannot contain its own digest.

use std::sync::Arc;

use arrow::datatypes::{Schema, SchemaRef};
use arrow::ipc::writer::{DictionaryTracker, IpcDataGenerator, IpcWriteOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vortex::buffer::ByteBuffer;
use vortex::file::VortexFile;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_spec::vala::ids::TableVersion;

use super::{StoredBloom, VortexFormatError, WRITTEN_LAYOUTS, written_editions};
use crate::catalog::layout::PhysicalLayout;
use crate::catalog::physical_partition::PhysicalPartition;
use crate::parquet::footer::schema_fingerprint;

/// Metadata key carrying the tenant whose authenticated binding wrote the
/// object, spelled and valued exactly as the Parquet footer's tenant field.
pub const KEY_TENANT: &str = crate::parquet::footer::KEY_TENANT;
/// Metadata key carrying the original Arrow schema as one IPC Schema message.
pub const KEY_SCHEMA: &str = "wyrd.bifrost.schema.v1";
/// Metadata key carrying the deterministic JSON [`VortexFileIdentityV1`].
pub const KEY_IDENTITY: &str = "wyrd.bifrost.identity.v1";

/// The writer recipe a sealed file was produced with.
///
/// Immutable writing facts only: the editions and owned layouts the writer
/// enabled, and the ordered Bloom columns with their resolved policy. The
/// session's edition enforcement, not the recipe, refuses an unknown layout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VortexRecipeV1 {
    /// Enabled write editions, in the order this build lists them.
    pub editions: Vec<String>,
    /// Owned structural layouts the writer routes through.
    pub layouts: Vec<String>,
    /// Bloom-filtered columns, in the table's canonical Bloom order.
    pub blooms: Vec<StoredBloom>,
}

/// The immutable writing facts one object is sealed for.
///
/// Everything a writer chose the object under: the committed object identity,
/// the table version its rows were accepted under, its exact physical
/// partition (time, spec and dimension values) and the resolved physical
/// layout (partition spec, sort order and Bloom set). These are file-bound
/// writing facts, not a copy of mutable catalog authority: a reader holding
/// the facts it expects compares them with [`VortexSeal::verify`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedObjectV1 {
    /// Committed object identity the object was written for.
    pub object_identity: String,
    /// Table version every row of the object was accepted under.
    pub table_version: TableVersion,
    /// Canonical text of the object's physical partition, spec id included
    /// whenever it is not the default spec.
    pub partition: String,
    /// The resolved physical layout the object was written with.
    pub layout: PhysicalLayoutWire,
}

impl SealedObjectV1 {
    /// Binds `object_identity` to the version, partition and layout a writer
    /// chose it under.
    #[must_use]
    pub fn new(
        object_identity: &str,
        table_version: TableVersion,
        partition: &PhysicalPartition,
        layout: &PhysicalLayout,
    ) -> Self {
        Self {
            object_identity: object_identity.to_owned(),
            table_version,
            partition: partition.to_string(),
            layout: layout.to_wire(),
        }
    }
}

/// Facts a Scribe recovery stage records about the claim member it holds.
///
/// Opaque to the format owner: Scribe encodes and decodes the value, and the
/// seal only carries it under the identity digest so it cannot be edited apart
/// from the file it describes.
pub type StagedMemberFacts = String;

/// The identity document stored under [`KEY_IDENTITY`].
///
/// Deserialization accepts exactly these fields: an unknown or duplicated
/// field, trailing bytes or a wrong type refuses the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VortexFileIdentityV1 {
    /// Tenant whose authenticated binding wrote the object.
    pub tenant: String,
    /// The immutable writing facts the object was sealed for.
    pub object: SealedObjectV1,
    /// Lowercase hex of the exact schema fingerprint of the original schema.
    pub schema_fingerprint: String,
    /// Lowercase hex SHA-256 of the exact [`KEY_SCHEMA`] bytes.
    pub schema_sha256: String,
    /// The writer recipe.
    pub recipe: VortexRecipeV1,
    /// Scribe's staged-member facts, present only on a recovery stage run.
    pub staged_member: Option<StagedMemberFacts>,
}

/// Why an opened file's seal was refused.
#[derive(Debug, thiserror::Error)]
pub enum SealRefusal {
    /// The file does not prove the reading tenant: its tenant segment is
    /// missing or names another tenant.
    #[error("Bifrost Vortex seal does not prove the reading tenant: {0}")]
    Tenant(String),
    /// The file's schema or identity segment is missing or malformed.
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
}

impl VortexSeal {
    /// Seals `schema` for `object`, written by `tenant` with `blooms`.
    #[must_use]
    pub fn new(
        schema: &SchemaRef,
        object: SealedObjectV1,
        tenant: DataTenantId,
        blooms: Vec<StoredBloom>,
        staged_member: Option<StagedMemberFacts>,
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
                object,
                schema_fingerprint: hex::encode(schema_fingerprint(schema).0),
                schema_sha256: hex::encode(Sha256::digest(schema_ipc.as_slice())),
                recipe: VortexRecipeV1 {
                    editions: written_editions().to_vec(),
                    layouts: WRITTEN_LAYOUTS.iter().map(|id| (*id).to_owned()).collect(),
                    blooms,
                },
                staged_member,
            },
            schema: Arc::clone(schema),
            schema_ipc,
        }
    }

    /// The three keyed segments a writer stores with the file.
    ///
    /// # Errors
    ///
    /// Returns [`VortexFormatError::Seal`] when the identity cannot be encoded.
    pub fn segments(&self) -> Result<[(&'static str, ByteBuffer); 3], VortexFormatError> {
        let identity = serde_json::to_vec(&self.identity)
            .map_err(|error| VortexFormatError::Seal(error.to_string()))?;
        Ok([
            (
                KEY_TENANT,
                ByteBuffer::copy_from(self.identity.tenant.as_bytes()),
            ),
            (KEY_SCHEMA, self.schema_ipc.clone()),
            (KEY_IDENTITY, ByteBuffer::from(identity)),
        ])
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
    /// footer tenant; the writing facts are compared where Parquet compares
    /// them, at writing ([`Self::verify`]) and promotion. Nothing is decoded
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
    /// read by `tenant`: [`Self::read_schema`] plus the identity document.
    ///
    /// # Errors
    ///
    /// As [`Self::read_schema`], and [`SealRefusal::Invalid`] when the
    /// identity segment is missing or malformed.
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
        Ok(Self {
            identity,
            schema: Arc::new(schema),
            schema_ipc,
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

    /// Checks that this seal binds exactly `expected`, written against
    /// `schema`.
    ///
    /// This is the comparison a writer re-inspecting its own object and a
    /// promoter holding the facts it recorded apply after [`Self::read`] has
    /// proved the tenant.
    ///
    /// # Errors
    ///
    /// Returns [`SealRefusal::Invalid`] naming the first fact that differs:
    /// object identity, table version, partition, layout (its partition spec,
    /// sort order and Bloom set included), or schema.
    pub fn verify(&self, expected: &SealedObjectV1, schema: &Schema) -> Result<(), SealRefusal> {
        let found = &self.identity.object;
        let facts = [
            (
                "object identity",
                found.object_identity == expected.object_identity,
            ),
            (
                "table version",
                found.table_version == expected.table_version,
            ),
            ("partition", found.partition == expected.partition),
            ("layout", found.layout == expected.layout),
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
