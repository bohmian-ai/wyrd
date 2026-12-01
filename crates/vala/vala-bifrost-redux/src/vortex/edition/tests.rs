// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

use std::sync::Arc;

use crate::vortex::test_session::assert_arrays_eq;
use arrow::array::ArrayRef as ArrowArrayRef;
use arrow::array::StringArray;
use parquet_variant_compute::json_to_variant;
use vortex::VortexSessionDefault;
use vortex::array::ArrayRef;
use vortex::array::IntoArray;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::ListArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::StructArray;
use vortex::array::dtype::FieldNames;
use vortex::array::dtype::FieldPath;
use vortex::array::stream::ArrayStreamExt;
use vortex::array::validity::Validity;
use vortex::arrow::ArrowSessionExt;
use vortex::buffer::ByteBuffer;
use vortex::buffer::ByteBufferMut;
use vortex::buffer::buffer;
use vortex::editions::EditionId;
use vortex::editions::EditionSessionExt;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::error::VortexResult;
use vortex::expr::ArrayExprExt;
use vortex::expr::eq;
use vortex::expr::get_item;
use vortex::expr::lit;
use vortex::expr::root;
use vortex::file::OpenOptionsSessionExt;
use vortex::file::WriteOptionsSessionExt;
use vortex::file::WriteStrategyBuilder;
use vortex::layout::LayoutRef;
use vortex::layout::VTable;
use vortex::session::VortexSession;

use crate::vortex::bloom::WyrdBloom;
use crate::vortex::edition::BloomColumn;
use crate::vortex::edition::initialize;
use crate::vortex::edition::wyrd_table_strategy;
use crate::vortex::list::WyrdList;
use crate::vortex::variant::WyrdVariant;

/// A file metadata key for the round trip; the embedder owns real keys.
const SEAL_KEY: &str = "test.seal";

/// A table with an indexed id, a list column and a Variant column.
fn table(session: &VortexSession) -> VortexResult<ArrayRef> {
    let ids = PrimitiveArray::from_iter(0..10i64).into_array();
    let tags = ListArray::try_new(
        PrimitiveArray::from_iter(0..20i32).into_array(),
        buffer![0u32, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20].into_array(),
        Validity::NonNullable,
        &mut session.create_execution_ctx(),
    )?
    .into_array();
    let json: ArrowArrayRef = Arc::new(StringArray::from_iter(
        (0..10).map(|row| Some(format!(r#"{{"a":{row}}}"#))),
    ));
    let variant = ParquetVariant::from_arrow_variant(&json_to_variant(&json)?, &session.arrow())?;
    Ok(StructArray::try_new(
        FieldNames::from(["id", "tags", "v"]),
        vec![ids, tags, variant],
        10,
        Validity::NonNullable,
    )?
    .into_array())
}

async fn write(session: &VortexSession, array: ArrayRef) -> VortexResult<ByteBuffer> {
    let bloom = BloomColumn::try_new(FieldPath::from_name("id"), 1, 0.01)?;
    let strategy = WriteStrategyBuilder::from_session(session)
        .with_table_customizer(move |table| wyrd_table_strategy(table, &[bloom]))
        .build();
    let mut bytes = ByteBufferMut::empty();
    session
        .write_options()
        .with_strategy(strategy)
        .with_metadata_segment(SEAL_KEY, ByteBuffer::copy_from(b"seal"))
        .write(&mut bytes, array.to_array_stream())
        .await?;
    Ok(bytes.freeze())
}

fn layout_ids(layout: &LayoutRef, ids: &mut Vec<String>) -> VortexResult<()> {
    ids.push(layout.encoding_id().to_string());
    for child in layout.children()? {
        layout_ids(&child, ids)?;
    }
    Ok(())
}

/// A file written with the Wyrd edition uses all three owned layouts, keeps its keyed metadata,
/// reads back the rows written, and prunes by the Bloom filter.
#[tokio::test]
async fn test_file_round_trip_uses_owned_layouts() -> VortexResult<()> {
    let session = VortexSession::default();
    initialize(&session)?;
    let array = table(&session)?;
    let bytes = write(&session, array.clone()).await?;

    let file = session
        .open_options()
        .include_metadata()
        .open_buffer(bytes)?;
    let mut ids = Vec::new();
    layout_ids(file.footer().layout(), &mut ids)?;
    for owned in [WyrdBloom.id(), WyrdList.id(), WyrdVariant.id()] {
        assert!(ids.contains(&owned.to_string()), "{owned} not in {ids:?}");
    }
    assert_eq!(
        file.metadata_segment(SEAL_KEY).map(ByteBuffer::as_slice),
        Some(b"seal".as_slice())
    );

    let read = file.scan()?.into_array_stream()?.read_all().await?;
    let mut exec = session.create_execution_ctx();
    for field in ["id", "tags"] {
        let column = |array: &ArrayRef| array.clone().apply(&get_item(field, root()));
        assert_arrays_eq(&column(&read)?, &column(&array)?, &mut exec);
    }

    let filter = eq(get_item("id", root()), lit(-1i64)).bind(file.dtype())?;
    let none = file
        .scan()?
        .with_filter(filter)
        .into_array_stream()?
        .read_all()
        .await?;
    assert_eq!(none.len(), 0);
    Ok(())
}

/// A session without the Wyrd layouts refuses a file that uses them.
#[tokio::test]
async fn test_unknown_layout_is_rejected() -> VortexResult<()> {
    let writer = VortexSession::default();
    initialize(&writer)?;
    let bytes = write(&writer, table(&writer)?).await?;

    let reader = VortexSession::default();
    let read = match reader.open_options().open_buffer(bytes) {
        Ok(file) => match file.scan() {
            Ok(scan) => scan.into_array_stream()?.read_all().await.map(drop),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    let error = read.err().map(|error| error.to_string());
    assert!(
        error
            .as_deref()
            .is_some_and(|error| error.contains("wyrd.")),
        "a reader without the Wyrd layouts read the file: {error:?}"
    );
    Ok(())
}

/// Without the Wyrd edition enabled the writer refuses the owned layouts, and an edition that
/// was never declared cannot be enabled.
#[tokio::test]
async fn test_unknown_or_disabled_edition_is_rejected() -> VortexResult<()> {
    let session = VortexSession::default();
    assert!(
        session
            .enable_edition(EditionId::new("wyrd", 2027, 1, 0))
            .is_err()
    );
    let error = write(&session, table(&session)?)
        .await
        .err()
        .map(|error| error.to_string());
    assert!(
        error
            .as_deref()
            .is_some_and(|error| error.contains("not permitted")),
        "{error:?}"
    );
    Ok(())
}
