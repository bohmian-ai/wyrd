//! Identity fields a Bifrost-written Parquet object carries in its footer.
//!
//! Every Oracle scan compares the footer tenant with the query's tenant once
//! per opened file, which is what proves tenancy without a per-row column.
//! Size and shape are not part of this contract: row-group and file sizes are
//! soft writer targets, and standard Parquet parsing owns structural validity.

use arrow::datatypes::Schema;
use parquet::file::metadata::{FileMetaData, KeyValue};

use wyrd_spec::DataTenantId;

use crate::schema::SchemaFingerprint;

/// Footer key carrying the Wyrd schema fingerprint an object was sealed against.
pub const KEY_SCHEMA: &str = "wyrd.bifrost.schema_fingerprint";
/// Footer key carrying the committed object identity an object was sealed for.
pub const KEY_OBJECT: &str = "wyrd.bifrost.object_identity";
/// Footer key carrying the tenant whose authenticated binding wrote the object.
pub const KEY_TENANT: &str = "wyrd.bifrost.tenant";

/// Returns the footer field that binds an object to `tenant`.
///
/// Every Bifrost producer — the Scribe writer and Forge rewrites — appends this
/// field from the same authenticated table binding that chose the object's
/// tenant-scoped location, so the stamped value can never disagree with the
/// path it was written under.
#[must_use]
pub fn tenant_key_value(tenant: DataTenantId) -> KeyValue {
    KeyValue::new(KEY_TENANT.to_owned(), tenant.to_string())
}

/// Checks that `footer` was written for `tenant`.
///
/// This is the per-file tenant proof every Oracle scan applies once when it
/// opens an object, before any row of it is decoded. There is no fallback: an
/// object whose footer names no tenant is refused exactly like one that names
/// another tenant.
///
/// # Errors
/// Returns a refusal when the tenant field is missing, duplicated, or names a
/// different tenant.
pub fn verify_footer_tenant(footer: &FileMetaData, tenant: DataTenantId) -> Result<(), String> {
    if footer_value(footer, KEY_TENANT)? != tenant.to_string() {
        return Err("Bifrost footer tenant does not match the reading tenant".to_owned());
    }
    Ok(())
}

/// Returns the exact schema fingerprint producers stamp and readers compare.
#[must_use]
pub fn schema_fingerprint(schema: &Schema) -> SchemaFingerprint {
    SchemaFingerprint::from_arrow_schema_exact(schema)
}

/// Returns the single value of footer field `key`.
///
/// # Errors
/// Returns a refusal when the footer has no metadata or the field is missing,
/// valueless, or duplicated.
fn footer_value<'footer>(footer: &'footer FileMetaData, key: &str) -> Result<&'footer str, String> {
    let mut matches = footer
        .key_value_metadata()
        .into_iter()
        .flatten()
        .filter(|entry| entry.key == key);
    let first = matches
        .next()
        .and_then(|entry| entry.value.as_deref())
        .ok_or_else(|| format!("Bifrost footer field `{key}` is missing"))?;
    if matches.next().is_some() {
        return Err(format!("Bifrost footer field `{key}` is duplicated"));
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, TimeUnit};
    use parquet::arrow::ArrowWriter;
    use parquet::file::metadata::ParquetMetaData;
    use parquet::file::properties::WriterProperties;
    use parquet::file::reader::{FileReader, SerializedFileReader};

    use super::*;

    /// Writes `batch` with `metadata` and returns the parsed footer.
    ///
    /// # Panics
    /// Panics when the fixture cannot write or reread its own object.
    fn footer_with_metadata(batch: &RecordBatch, metadata: Vec<KeyValue>) -> ParquetMetaData {
        let mut bytes = Vec::new();
        let properties = WriterProperties::builder()
            .set_key_value_metadata(Some(metadata))
            .build();
        let mut writer = ArrowWriter::try_new(&mut bytes, batch.schema(), Some(properties))
            .expect("fixture writer");
        writer.write(batch).expect("fixture rows");
        writer.close().expect("fixture footer");
        SerializedFileReader::new(bytes::Bytes::from(bytes))
            .expect("fixture footer parses")
            .metadata()
            .clone()
    }

    /// The per-file tenant proof accepts only the owning tenant's footer.
    ///
    /// A footer naming another tenant, naming none, or naming the tenant twice
    /// is refused, so an object written without the tenant field can never be
    /// read as if it belonged to the caller.
    ///
    /// # Panics
    /// Panics when a foreign, missing, or ambiguous footer tenant verifies, or
    /// the owning tenant's footer does not.
    #[test]
    fn footer_tenant_proof_refuses_missing_and_foreign_tenants() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "observed_at",
            DataType::Timestamp(TimeUnit::Microsecond, None),
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(TimestampMicrosecondArray::from(vec![1]))],
        )
        .expect("batch");
        let owner = DataTenantId::new_v7();
        let owner_footer = footer_with_metadata(&batch, vec![tenant_key_value(owner)]);
        verify_footer_tenant(owner_footer.file_metadata(), owner)
            .expect("the owner's footer verifies");
        assert!(
            verify_footer_tenant(owner_footer.file_metadata(), DataTenantId::new_v7()).is_err()
        );
        let missing = footer_with_metadata(&batch, Vec::new());
        assert!(verify_footer_tenant(missing.file_metadata(), owner).is_err());
        let twice = footer_with_metadata(
            &batch,
            vec![tenant_key_value(owner), tenant_key_value(owner)],
        );
        assert!(verify_footer_tenant(twice.file_metadata(), owner).is_err());
    }
}
