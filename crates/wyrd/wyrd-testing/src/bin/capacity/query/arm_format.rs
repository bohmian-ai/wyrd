//! Arm-specific persisted format configuration for the Vortex candidate arm.

use std::path::Path;

use arrow::datatypes::SchemaRef;
use iceberg::spec::DataFileFormat;

use super::format::DataFormat;

/// Persisted data file format expected in Iceberg manifests on this arm.
pub const EXPECTED_FORMAT: DataFormat = DataFormat::Vortex;

/// Maps an Iceberg manifest `DataFileFormat` onto [`DataFormat`] for this arm.
///
/// # Errors
///
/// Returns an error when the Iceberg format is neither Parquet nor Vortex.
pub fn from_iceberg(format: DataFileFormat) -> Result<DataFormat, String> {
    match format {
        DataFileFormat::Parquet => Ok(DataFormat::Parquet),
        DataFileFormat::Vortex => Ok(DataFormat::Vortex),
        other => Err(format!("unsupported Iceberg data file format `{other:?}`")),
    }
}

/// Opens the sealed Vortex file at `path` and returns its stored Arrow schema
/// and footer row count.
///
/// # Errors
///
/// Returns the open, seal, schema-conversion, or row-count overflow failure.
pub fn inspect_vortex(path: &Path) -> Result<(SchemaRef, i64), String> {
    let run = vala_bifrost_redux::vortex::SealedRun::open_recovered(path)
        .map_err(|error| error.to_string())?;
    let schema = run.stored_schema().map_err(|error| error.to_string())?;
    let rows = i64::try_from(run.footer().row_count()).map_err(|error| error.to_string())?;
    Ok((schema, rows))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, RecordBatch, StringArray, StructArray};
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use iceberg::spec::DataFileFormat;
    use parquet::arrow::ArrowWriter;
    use wyrd_spec::DataTenantId;

    use super::*;
    use crate::query::format::{inspect_data_file, verify_promoted_files};
    use crate::query::telemetry;
    use crate::query::ui::workload::published_rows_in;

    /// Writes a genuine sealed Vortex file containing `batch` at `path`.
    fn write_sealed_vortex(path: &Path, batch: &RecordBatch) {
        let file = std::fs::File::create(path).expect("create vortex");
        let mut writer = vala_bifrost_redux::vortex::BifrostVortexWriter::try_new(
            file,
            &batch.schema(),
            "t",
            &[],
        )
        .expect("vortex writer");
        writer.write(batch).expect("write vortex batch");
        writer
            .finish(
                DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant id"),
                None,
            )
            .expect("finish vortex");
    }

    /// Writes a genuine Parquet file containing `batch` at `path`.
    fn write_parquet(path: &Path, batch: &RecordBatch) {
        let file = std::fs::File::create(path).expect("create parquet");
        let mut writer = ArrowWriter::try_new(file, batch.schema(), None).expect("parquet writer");
        writer.write(batch).expect("write parquet batch");
        writer.close().expect("close parquet");
    }

    /// Returns a two-row span-shaped batch with shredded `attributes.typed_value`.
    fn span_batch() -> RecordBatch {
        let typed_fields = Fields::from(vec![
            Field::new("http.route", DataType::Utf8, true),
            Field::new("service.name", DataType::Utf8, true),
        ]);
        let attrs_fields = Fields::from(vec![Field::new(
            "typed_value",
            DataType::Struct(typed_fields.clone()),
            true,
        )]);
        let schema = Arc::new(Schema::new(vec![
            Field::new("span_id", DataType::Utf8, false),
            Field::new("attributes", DataType::Struct(attrs_fields.clone()), true),
        ]));
        let typed = StructArray::new(
            typed_fields,
            vec![
                Arc::new(StringArray::from(vec![Some("/api"), Some("/health")])),
                Arc::new(StringArray::from(vec![Some("svc"), Some("svc")])),
            ],
            None,
        );
        let attrs = StructArray::new(attrs_fields, vec![Arc::new(typed)], None);
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec!["span-1", "span-2"])),
                Arc::new(attrs),
            ],
        )
        .expect("span batch")
    }

    /// Returns a three-row event-shaped batch.
    fn event_batch() -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "event_id",
            DataType::Int64,
            false,
        )]));
        RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![1, 2, 3]))])
            .expect("event batch")
    }

    /// On the Vortex arm, `inspect_data_file`, `shredded_keys`, and
    /// `published_rows_in` read both Parquet and sealed Vortex files accurately
    /// and reject renamed or corrupt files.
    ///
    /// # Panics
    ///
    /// Panics when a valid file is rejected or a mismatched file is accepted.
    #[test]
    fn vortex_and_parquet_footers_are_read_and_mismatches_rejected() {
        let root = tempfile::tempdir().expect("store");
        let spans_dir = root.path().join("tenants/t/traces/spans/data");
        std::fs::create_dir_all(&spans_dir).expect("spans dir");

        let vortex_path = spans_dir.join("a.vortex");
        write_sealed_vortex(&vortex_path, &span_batch());

        let parquet_path = spans_dir.join("b.parquet");
        write_parquet(&parquet_path, &span_batch());

        let vortex_footer = inspect_data_file(&vortex_path).expect("vortex footer");
        assert_eq!(vortex_footer.format, DataFormat::Vortex);
        assert_eq!(vortex_footer.row_count, 2);

        let parquet_footer = inspect_data_file(&parquet_path).expect("parquet footer");
        assert_eq!(parquet_footer.format, DataFormat::Parquet);
        assert_eq!(parquet_footer.row_count, 2);

        assert_eq!(
            telemetry::shredded_keys(&vortex_path).expect("vortex shredded keys"),
            Some(vec!["http.route".to_owned(), "service.name".to_owned()])
        );
        assert_eq!(
            published_rows_in(root.path(), telemetry::TABLE).expect("published rows"),
            4
        );

        let renamed_parquet_as_vortex = root.path().join("fake.vortex");
        std::fs::copy(&parquet_path, &renamed_parquet_as_vortex).expect("copy parquet");
        assert!(
            inspect_data_file(&renamed_parquet_as_vortex).is_err(),
            "parquet bytes renamed to .vortex must fail"
        );

        let renamed_vortex_as_parquet = root.path().join("fake.parquet");
        std::fs::copy(&vortex_path, &renamed_vortex_as_parquet).expect("copy vortex");
        assert!(
            inspect_data_file(&renamed_vortex_as_parquet).is_err(),
            "vortex bytes renamed to .parquet must fail"
        );
    }

    /// Promotion proof accepts genuine promoted Vortex files and refuses
    /// Parquet-labeled manifests or Parquet bytes disguised with `.vortex`.
    ///
    /// # Panics
    ///
    /// Panics when a valid promotion is refused or a mismatched one is accepted.
    #[test]
    fn promotion_proof_accepts_vortex_and_refuses_mismatched_format() {
        let root = tempfile::tempdir().expect("store");
        let data_dir = root.path().join("tenants/t/datasets/events/data");
        std::fs::create_dir_all(&data_dir).expect("data dir");

        let vortex_path = data_dir.join("part-0.vortex");
        write_sealed_vortex(&vortex_path, &event_batch());
        let file_url = url::Url::from_file_path(&vortex_path)
            .expect("file url")
            .to_string();

        assert_eq!(
            verify_promoted_files(
                "bifrost.datasets.events",
                root.path(),
                DataFormat::Vortex,
                &[(DataFileFormat::Vortex, file_url.clone())],
                std::slice::from_ref(&vortex_path),
            )
            .expect("valid vortex promotion"),
            1
        );

        assert!(
            verify_promoted_files(
                "bifrost.datasets.events",
                root.path(),
                DataFormat::Vortex,
                &[(DataFileFormat::Parquet, file_url)],
                std::slice::from_ref(&vortex_path),
            )
            .is_err(),
            "manifest declaring Parquet on Vortex arm must be refused"
        );

        let disguised = data_dir.join("disguised.vortex");
        write_parquet(&disguised, &event_batch());
        let disguised_url = url::Url::from_file_path(&disguised)
            .expect("file url")
            .to_string();
        assert!(
            verify_promoted_files(
                "bifrost.datasets.events",
                root.path(),
                DataFormat::Vortex,
                &[(DataFileFormat::Vortex, disguised_url)],
                &[disguised],
            )
            .is_err(),
            "parquet bytes at a .vortex manifest path must be refused"
        );
    }
}
