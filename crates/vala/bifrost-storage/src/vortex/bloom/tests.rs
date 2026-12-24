// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

use std::sync::Arc;

use crate::vortex::test_session::CountingSegmentSource;
use crate::vortex::test_session::TestSegments;
use crate::vortex::test_session::assert_arrays_eq;
use futures_util::FutureExt;
use vortex::array::ArrayContext;
use vortex::array::ArrayRef;
use vortex::array::DeserializeMetadata;
use vortex::array::IntoArray;
use vortex::array::MaskFuture;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::ChunkedArray;
use vortex::array::arrays::FixedSizeListArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::buffer::BufferHandle;
use vortex::array::dtype::DType;
use vortex::array::dtype::Nullability;
use vortex::array::dtype::PType;
use vortex::array::scalar::Scalar;
use vortex::array::validity::Validity;
use vortex::buffer::ByteBuffer;
use vortex::error::VortexResult;
use vortex::expr::Expression;
use vortex::expr::and;
use vortex::expr::cast;
use vortex::expr::eq;
use vortex::expr::gt;
use vortex::expr::lit;
use vortex::expr::not;
use vortex::expr::or;
use vortex::expr::root;
use vortex::functions::expr::list_contains;
use vortex::layout::LayoutBuildContext;
use vortex::layout::LayoutReaderContext;
use vortex::layout::LayoutRef;
use vortex::layout::LayoutStrategy;
use vortex::layout::VTable;
use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
use vortex::layout::segments::SegmentFuture;
use vortex::layout::segments::SegmentId;
use vortex::layout::segments::SegmentSource;
use vortex::layout::sequence::SequenceId;
use vortex::layout::sequence::SequentialArrayStreamExt;
use vortex::mask::Mask;
use vortex::session::VortexSession;
use vortex::session::registry::ReadContext;

use super::BLOOM_V2_BLOCK_ROWS;
use super::BloomData;
use super::BloomV2LayoutMetadata;
use super::BloomV2Metadata;
use super::MAX_ZONE_ROWS;
use super::WyrdBloom;
use super::WyrdBloomV1;
use super::writer::WyrdBloomStrategy;
use super::writer::v1_test_writer::WyrdBloomV1Strategy;
use crate::vortex::test_session::new_session;

const ROWS: usize = 2 * MAX_ZONE_ROWS + 1000;

#[derive(Clone, Copy, Debug)]
enum Family {
    Int32,
    Int64,
    Utf8,
    Binary,
    FixedSizeBinary,
}

/// A column of `family` holding `values`, with each value's distinct encoding.
fn column(family: Family, values: &[Option<i64>]) -> VortexResult<ArrayRef> {
    Ok(match family {
        Family::Int32 => PrimitiveArray::from_option_iter(
            values
                .iter()
                .map(|value| value.map(|value| i32::try_from(value).unwrap_or(i32::MAX))),
        )
        .into_array(),
        Family::Int64 => PrimitiveArray::from_option_iter(values.iter().copied()).into_array(),
        Family::Utf8 => VarBinViewArray::from_iter_nullable_str(
            values
                .iter()
                .map(|value| value.map(|value| format!("v{value}"))),
        )
        .into_array(),
        Family::Binary => VarBinViewArray::from_iter_nullable_bin(
            values.iter().map(|value| value.map(i64::to_le_bytes)),
        )
        .into_array(),
        Family::FixedSizeBinary => {
            let bytes = PrimitiveArray::from_iter(
                values
                    .iter()
                    .flat_map(|value| value.unwrap_or_default().to_be_bytes()),
            );
            FixedSizeListArray::try_new(
                bytes.into_array(),
                8,
                Validity::from_iter(values.iter().map(Option::is_some)),
                values.len(),
            )?
            .into_array()
        }
    })
}

/// `ROWS` rows with duplicates (`row / 2`) and a null in every fifth row.
fn present_values() -> Vec<Option<i64>> {
    (0..ROWS)
        .map(|row| (row % 5 != 0).then(|| i64::try_from(row / 2).unwrap_or(i64::MAX)))
        .collect()
}

async fn write(
    session: &VortexSession,
    array: ArrayRef,
) -> VortexResult<(TestSegments, LayoutRef)> {
    let segments = TestSegments::default();
    let (ptr, eof) = SequenceId::root().split();
    let layout = WyrdBloomStrategy::new(
        7,
        0.01,
        Arc::new(ChunkedLayoutStrategy::new(FlatLayoutStrategy::default())),
    )?
    .write_stream(
        ArrayContext::empty().into(),
        Arc::new(segments.clone()),
        array.to_array_stream().sequenced(ptr),
        eof,
        session,
    )
    .await?;
    Ok((segments, layout))
}

/// The validated directory of a written Bloom layout.
fn indexed(layout: &LayoutRef) -> &BloomData {
    Option::as_ref(layout.as_::<WyrdBloom>()).expect("the writer emits a valid directory")
}

/// The rows `expr` may match after Bloom pruning over the whole column.
async fn prune(
    session: &VortexSession,
    layout: &LayoutRef,
    segments: Arc<dyn SegmentSource>,
    expr: Expression,
) -> VortexResult<Mask> {
    let reader = layout.new_reader("".into(), segments, session, &LayoutReaderContext::new())?;
    let expr = expr.bind(reader.dtype())?;
    let rows = usize::try_from(layout.row_count())?;
    reader
        .pruning_evaluation(&(0..layout.row_count()), &expr, Mask::new_true(rows))?
        .await
}

/// The value at `row` as a literal of the column's own type.
fn scalar(array: &ArrayRef, row: usize, session: &VortexSession) -> VortexResult<Scalar> {
    array.execute_scalar(row, &mut session.create_execution_ctx())
}

/// Values inserted into a zone are never pruned, by `=` from either side or by `IN`, and a value
/// in no zone is pruned everywhere.
async fn test_inserted_values_are_never_pruned_case(family: Family) -> VortexResult<()> {
    let session = new_session();
    let values = present_values();
    let array = column(family, &values)?;
    let chunked = ChunkedArray::try_new(
        vec![
            column(family, &values[..100])?,
            column(family, &values[100..])?,
        ],
        array.dtype().clone(),
    )?
    .into_array();
    let (segments, layout) = write(&session, chunked).await?;
    let bloom = indexed(&layout);
    assert_eq!(bloom.field_id(), 7);
    assert_eq!(
        layout.segment_ids().len(),
        1,
        "wyrd.bloom.v2 writes strictly one packed segment per column"
    );
    let blocks: Vec<_> = bloom.blocks().iter().map(|block| block.count).collect();
    assert_eq!(
        blocks,
        vec![u64::try_from(ROWS)?],
        "rows within BLOOM_V2_BLOCK_ROWS pack into a single coarse block"
    );

    let read = layout
        .new_reader(
            "".into(),
            Arc::new(segments.clone()),
            &session,
            &LayoutReaderContext::new(),
        )?
        .projection_evaluation(
            &(0..layout.row_count()),
            &root().bind(layout.dtype())?,
            MaskFuture::new_true(ROWS),
        )?
        .await?;
    assert_arrays_eq(&read, &array, &mut session.create_execution_ctx());

    let absent = column(family, &[Some(-1)])?;
    let absent = scalar(&absent, 0, &session)?;
    for row in (1..ROWS).step_by(997).filter(|row| values[*row].is_some()) {
        let present = scalar(&array, row, &session)?;
        for expr in [
            eq(root(), lit(present.clone())),
            eq(lit(present.clone()), root()),
            list_contains(
                lit(Scalar::list(
                    array.dtype().clone(),
                    vec![absent.clone(), present.clone()],
                    Nullability::NonNullable,
                )),
                root(),
            ),
        ] {
            let mask = prune(&session, &layout, Arc::new(segments.clone()), expr.clone()).await?;
            assert!(
                mask.value(row),
                "{expr} pruned row {row}, which holds the value"
            );
        }
    }

    let mask = prune(
        &session,
        &layout,
        Arc::new(segments),
        eq(root(), lit(absent)),
    )
    .await?;
    assert!(mask.all_false(), "a value in no zone prunes every zone");
    Ok(())
}

#[tokio::test]
async fn test_inserted_values_are_never_pruned() -> VortexResult<()> {
    // int32
    test_inserted_values_are_never_pruned_case(Family::Int32).await?;
    // int64
    test_inserted_values_are_never_pruned_case(Family::Int64).await?;
    // utf8
    test_inserted_values_are_never_pruned_case(Family::Utf8).await?;
    // binary
    test_inserted_values_are_never_pruned_case(Family::Binary).await?;
    // fixed_size_binary
    test_inserted_values_are_never_pruned_case(Family::FixedSizeBinary).await?;
    Ok(())
}

/// Predicates a filter cannot decide keep their rows: a null literal, a cast column, negation, range comparison, and any `OR` with such a predicate.
async fn test_undecidable_predicates_are_not_pruned_case(expr: Expression) -> VortexResult<()> {
    let session = new_session();
    let array = column(Family::Int32, &present_values())?;
    let (segments, layout) = write(&session, array).await?;
    let counting = CountingSegmentSource::new(Arc::new(segments));
    let mask = prune(&session, &layout, Arc::new(counting.clone()), expr.clone()).await?;
    assert!(
        mask.all_true(),
        "{expr} pruned rows a filter cannot rule out"
    );
    assert_eq!(
        counting.requests(),
        0,
        "{expr} read Bloom filters it cannot use"
    );
    Ok(())
}

#[tokio::test]
async fn test_undecidable_predicates_are_not_pruned() -> VortexResult<()> {
    // null_literal
    test_undecidable_predicates_are_not_pruned_case(eq(
        root(),
        lit(Scalar::null(DType::Primitive(
            PType::I32,
            Nullability::Nullable,
        ))),
    ))
    .await?;
    // A column widened to compare with a wider literal is not the column the filter indexes.
    // cast_column
    test_undecidable_predicates_are_not_pruned_case(eq(
        cast(root(), DType::Primitive(PType::I64, Nullability::Nullable)),
        lit(-1i64),
    ))
    .await?;
    // not
    test_undecidable_predicates_are_not_pruned_case(not(eq(root(), lit(-1i32)))).await?;
    // range
    test_undecidable_predicates_are_not_pruned_case(gt(root(), lit(-1i32))).await?;
    // or_unknown
    test_undecidable_predicates_are_not_pruned_case(or(
        eq(root(), lit(-1i32)),
        gt(root(), lit(-1i32)),
    ))
    .await?;
    // in_with_null
    test_undecidable_predicates_are_not_pruned_case(list_contains(
        lit(Scalar::list(
            DType::Primitive(PType::I32, Nullability::Nullable),
            vec![
                Scalar::primitive(-1i32, Nullability::Nullable),
                Scalar::null(DType::Primitive(PType::I32, Nullability::Nullable)),
            ],
            Nullability::NonNullable,
        )),
        root(),
    ))
    .await?;
    Ok(())
}

/// `AND` prunes when either side does, `OR` only when both do.
#[tokio::test]
async fn test_and_or_combine_zone_proofs() -> VortexResult<()> {
    let session = new_session();
    let values = present_values();
    let array = column(Family::Int32, &values)?;
    let (segments, layout) = write(&session, array).await?;
    let source: Arc<dyn SegmentSource> = Arc::new(segments);
    let present = || lit(1i32);
    let absent = || lit(-1i32);

    let kept = [
        and(eq(root(), present()), gt(root(), lit(0i32))),
        or(eq(root(), absent()), eq(root(), present())),
        or(eq(root(), present()), eq(root(), absent())),
    ];
    for expr in kept {
        let mask = prune(&session, &layout, Arc::clone(&source), expr.clone()).await?;
        assert!(mask.value(2), "{expr} pruned row 2, which holds 1");
    }

    let pruned = [
        and(eq(root(), present()), eq(root(), absent())),
        and(gt(root(), lit(0i32)), eq(root(), absent())),
        or(eq(root(), absent()), eq(root(), lit(-2i32))),
    ];
    for expr in pruned {
        let mask = prune(&session, &layout, Arc::clone(&source), expr.clone()).await?;
        assert!(mask.all_false(), "{expr} kept rows no zone can match");
    }
    Ok(())
}

/// An empty column writes no zones, and an all-null column writes zones without filters that
/// prune equality without reading anything.
#[tokio::test]
async fn test_empty_and_all_null_columns() -> VortexResult<()> {
    let session = new_session();
    let (_, empty) = write(&session, column(Family::Utf8, &[])?).await?;
    assert_eq!(empty.row_count(), 0);
    assert!(indexed(&empty).blocks().is_empty());
    assert!(empty.segment_ids().is_empty());

    let (segments, nulls) = write(&session, column(Family::Utf8, &[None; 10])?).await?;
    let blocks = indexed(&nulls).blocks();
    assert_eq!(blocks.len(), 1);
    assert!(indexed(&nulls).segment().is_none() && blocks[0].values == 0);

    let counting = CountingSegmentSource::new(Arc::new(segments));
    let mask = prune(
        &session,
        &nulls,
        Arc::new(counting.clone()),
        eq(root(), lit("v1")),
    )
    .await?;
    assert!(mask.all_false());
    assert_eq!(counting.requests(), 0);
    Ok(())
}

/// The directory of a written Int32 column, its row count and its segments.
async fn directory() -> VortexResult<(
    BloomV2LayoutMetadata,
    u64,
    Vec<SegmentId>,
    TestSegments,
    LayoutRef,
)> {
    let session = new_session();
    let (segments, layout) = write(&session, column(Family::Int32, &present_values())?).await?;
    let metadata = WyrdBloom::metadata(layout.as_::<WyrdBloom>()).0;
    Ok((
        metadata,
        layout.row_count(),
        layout.segment_ids(),
        segments,
        layout,
    ))
}

/// Rebuilds the written layout around `metadata` and returns the rows a value in no block may
/// match.
async fn prune_with_directory(
    metadata: VortexResult<BloomV2LayoutMetadata>,
) -> VortexResult<(bool, Mask)> {
    let (_, rows, segments, test_segments, layout) = directory().await?;
    let session = new_session();
    let written = layout.as_::<WyrdBloom>();
    let rebuilt = WyrdBloom::build(
        &WyrdBloom,
        layout.dtype(),
        rows,
        &metadata,
        segments,
        written.children().as_ref(),
        &LayoutBuildContext {
            session: &session,
            array_read_ctx: &ReadContext::new(Vec::new()),
        },
    )?;
    let indexed = Option::as_ref(&rebuilt).is_some();
    let mask = prune(
        &session,
        &rebuilt.into_layout(),
        Arc::new(test_segments),
        eq(root(), lit(-1i32)),
    )
    .await?;
    Ok((indexed, mask))
}

/// A directory that disagrees with the column, its rows or its segments still opens the column,
/// as Parquet skips a Bloom header it cannot read: no block is pruned and no filter is probed.
async fn test_malformed_directory_reads_as_unindexed_case(
    corrupt: fn(&mut BloomV2LayoutMetadata),
) -> VortexResult<()> {
    let (mut metadata, rows, ..) = directory().await?;
    let (indexed, mask) = prune_with_directory(Ok(metadata.clone())).await?;
    assert!(
        indexed && mask.all_false(),
        "the valid directory prunes every block"
    );
    corrupt(&mut metadata);
    let (indexed, mask) = prune_with_directory(Ok(metadata)).await?;
    assert!(!indexed);
    assert_eq!(mask.true_count(), usize::try_from(rows)?);
    Ok(())
}

#[tokio::test]
async fn test_malformed_directory_reads_as_unindexed() -> VortexResult<()> {
    // wrong_type
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.physical_type = 3;
    })
    .await?;
    // unknown_type
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.physical_type = 99;
    })
    .await?;
    // unknown_algorithm
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.algorithm = 2;
    })
    .await?;
    // bad_fpp
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.fpp = 1.0;
    })
    .await?;
    // summary_bitset_length not power of two
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.summary_bitset_length += 3;
    })
    .await?;
    // values_over_rows
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.blocks[0].value_count = m.blocks[0].row_count + 1;
    })
    .await?;
    // oversized_block
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.blocks[0].row_count = BLOOM_V2_BLOCK_ROWS as u64 + 1;
    })
    .await?;
    // gap
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.blocks[0].row_start = 1;
    })
    .await?;
    // short_coverage
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.blocks.pop();
    })
    .await?;
    // total_values mismatch
    test_malformed_directory_reads_as_unindexed_case(|m: &mut BloomV2LayoutMetadata| {
        m.total_values = 0;
    })
    .await?;
    // undecodable
    let undecodable = <BloomV2Metadata as DeserializeMetadata>::deserialize(&[0xff])?;
    let (indexed, mask) = prune_with_directory(undecodable).await?;
    assert!(!indexed && mask.all_true());
    Ok(())
}

/// A packed filter segment whose length differs from its directory entry is skipped: all rows are
/// kept for ordinary evaluation instead of probing a truncated filter.
#[tokio::test]
async fn test_short_filter_segment_is_skipped() -> VortexResult<()> {
    struct Truncating(TestSegments, SegmentId);
    impl SegmentSource for Truncating {
        fn request(&self, id: SegmentId) -> SegmentFuture {
            let truncate = id == self.1;
            self.0
                .request(id)
                .map(move |buffer| {
                    let buffer = buffer?;
                    if !truncate {
                        return Ok(buffer);
                    }
                    let bytes = buffer.try_into_host_sync()?;
                    Ok(BufferHandle::new_host(ByteBuffer::copy_from(
                        &bytes.as_slice()[..bytes.len() - 1],
                    )))
                })
                .boxed()
        }
    }

    let (_, rows, segments, test_segments, layout) = directory().await?;
    let session = new_session();
    let source = Arc::new(Truncating(test_segments, segments[0]));
    let mask = prune(&session, &layout, source, eq(root(), lit(-1i32))).await?;
    assert_eq!(
        mask.true_count(),
        usize::try_from(rows)?,
        "a truncated packed segment is skipped and all rows survive for ordinary evaluation"
    );
    Ok(())
}

/// The present values written as a Bloom column over a zone-mapped data layout, one zone map
/// and one Bloom zone per [`MAX_ZONE_ROWS`] rows.
async fn write_zoned(session: &VortexSession) -> VortexResult<(TestSegments, LayoutRef)> {
    use vortex::layout::layouts::zoned::writer::ZonedLayoutOptions;
    use vortex::layout::layouts::zoned::writer::ZonedStrategy;

    let segments = TestSegments::default();
    let (ptr, eof) = SequenceId::root().split();
    let data = ZonedStrategy::new(
        ChunkedLayoutStrategy::new(FlatLayoutStrategy::default()),
        FlatLayoutStrategy::default(),
        ZonedLayoutOptions {
            block_size: std::num::NonZeroUsize::new(MAX_ZONE_ROWS).expect("nonzero"),
            ..ZonedLayoutOptions::default()
        },
    );
    // The zoned child takes one block per chunk, as the edition's repartitioning feeds it.
    let values = present_values();
    let zoned_column = ChunkedArray::try_new(
        values
            .chunks(MAX_ZONE_ROWS)
            .map(|chunk| column(Family::Int32, chunk))
            .collect::<VortexResult<Vec<_>>>()?,
        DType::Primitive(PType::I32, Nullability::Nullable),
    )?
    .into_array();
    let layout = WyrdBloomStrategy::new(7, 0.01, Arc::new(data))?
        .write_stream(
            ArrayContext::empty().into(),
            Arc::new(segments.clone()),
            zoned_column.to_array_stream().sequenced(ptr),
            eof,
            session,
        )
        .await?;
    Ok((segments, layout))
}

/// Bloom pruning of one split over `layout`'s rows: whether the split is rejected, and the
/// Bloom-pruned splits and rows counted in the scan's usage.
async fn split_pruning(
    session: &VortexSession,
    layout: &LayoutRef,
    segments: TestSegments,
    expr: Expression,
) -> VortexResult<(bool, u64, u64)> {
    use vortex::layout::scan::metrics::ScanUsage;

    let reader = layout.new_reader(
        "".into(),
        Arc::new(segments),
        session,
        &LayoutReaderContext::new(),
    )?;
    let usage = Arc::new(ScanUsage::default());
    let rows = layout.row_count();
    let mask = reader
        .split_pruning_evaluation(
            &(0..rows),
            &expr.bind(reader.dtype())?,
            Mask::new_true(usize::try_from(rows)?),
            Some(&usage),
        )?
        .await?;
    let usage = usage.snapshot();
    Ok((
        mask.all_false(),
        usage.splits_pruned_bloom,
        usage.rows_pruned_bloom,
    ))
}

/// Split pruning counts a split in the scan's usage as Bloom-pruned exactly when the data layout
/// kept rows of it and the Bloom filters alone removed them all, with those rows: a split Bloom
/// keeps, or one the zone maps already emptied, counts nothing.
#[tokio::test]
async fn test_split_pruning_counts_only_splits_bloom_alone_rejects() -> VortexResult<()> {
    let session = new_session();
    let (segments, layout) = write(&session, column(Family::Int32, &present_values())?).await?;
    assert_eq!(
        split_pruning(&session, &layout, segments.clone(), eq(root(), lit(-1i32))).await?,
        (true, 1, u64::try_from(ROWS)?),
        "a value in no zone is rejected by Bloom alone"
    );
    assert_eq!(
        split_pruning(&session, &layout, segments, eq(root(), lit(1i32))).await?,
        (false, 0, 0),
        "a present value keeps the split"
    );

    let (segments, layout) = write_zoned(&session).await?;
    assert_eq!(
        split_pruning(&session, &layout, segments, eq(root(), lit(-1i32))).await?,
        (true, 0, 0),
        "zone maps alone empty the split"
    );
    Ok(())
}

/// `wyrd.bloom.v2` skips reading its packed segment completely when zone maps already rule out
/// every row, and reads strictly 1 packed segment when zone maps keep rows.
#[tokio::test]
async fn test_bloom_reads_only_filters_of_zones_the_zone_maps_keep() -> VortexResult<()> {
    use std::sync::Mutex;

    struct Recording(TestSegments, Arc<Mutex<Vec<SegmentId>>>);
    impl SegmentSource for Recording {
        fn request(&self, id: SegmentId) -> SegmentFuture {
            self.1.lock().expect("requests lock").push(id);
            self.0.request(id)
        }
    }

    let session = new_session();
    let (segments, layout) = write_zoned(&session).await?;
    let bloom_seg = indexed(&layout).segment().expect("one packed segment");

    // When zone maps rule out all rows, Bloom never requests its packed segment.
    let requests = Arc::new(Mutex::new(Vec::new()));
    let source = Arc::new(Recording(segments.clone(), Arc::clone(&requests)));
    let mask = prune(&session, &layout, source, eq(root(), lit(-1i32))).await?;
    assert!(mask.all_false());
    assert!(
        !requests.lock().expect("requests lock").contains(&bloom_seg),
        "zone maps emptied every row so the packed Bloom segment is never read"
    );

    // When zone maps keep the last zone, Bloom reads strictly its 1 packed segment.
    let zone2_start = 2 * MAX_ZONE_ROWS;
    let zone2_len = ROWS - zone2_start;
    let above = i32::try_from(zone2_start - 1)? / 2;
    let probed = i32::try_from(zone2_start)? / 2;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let source = Arc::new(Recording(segments, Arc::clone(&requests)));
    let mask = prune(
        &session,
        &layout,
        source,
        and(gt(root(), lit(above)), eq(root(), lit(probed))),
    )
    .await?;
    assert_eq!(
        (mask.first(), mask.true_count()),
        (Some(zone2_start), zone2_len),
        "zone maps prune the first two zones and Bloom keeps the last"
    );
    let bloom_reads = requests
        .lock()
        .expect("requests lock")
        .iter()
        .filter(|&&id| id == bloom_seg)
        .count();
    assert_eq!(
        bloom_reads, 1,
        "strictly one packed Bloom segment lookup per file"
    );
    Ok(())
}

/// A multi-block (> `BLOOM_V2_BLOCK_ROWS`) `wyrd.bloom.v2` column packs summary + sub-blocks into
/// strictly 1 segment, performs strictly 1 segment request even across multiple splits, rejects
/// absent keys via the file-level summary, and prunes non-matching coarse blocks while keeping
/// every inserted value with 0 false negatives.
#[tokio::test]
async fn test_bloom_v2_multi_block_single_segment_lookup_and_sub_block_pruning() -> VortexResult<()>
{
    let session = new_session();
    let total_rows = BLOOM_V2_BLOCK_ROWS + 16_384;
    let values: Vec<i64> = (0..i64::try_from(total_rows)?).collect();
    let array = PrimitiveArray::from_iter(values).into_array();
    let (segments, layout) = write(&session, array).await?;

    let directory = indexed(&layout);
    assert_eq!(
        layout.segment_ids().len(),
        1,
        "multi-block wyrd.bloom.v2 must still emit strictly 1 packed segment"
    );
    assert_eq!(directory.blocks().len(), 2, "two coarse blocks");
    assert_eq!(directory.blocks()[0].count, BLOOM_V2_BLOCK_ROWS as u64);
    assert_eq!(directory.blocks()[1].count, 16_384);

    let counting = CountingSegmentSource::new(Arc::new(segments));
    let reader = layout.new_reader(
        "id".into(),
        Arc::new(counting.clone()),
        &session,
        &LayoutReaderContext::new(),
    )?;

    // Probe a value that exists only in block 1 (row >= BLOOM_V2_BLOCK_ROWS).
    let target = i64::try_from(BLOOM_V2_BLOCK_ROWS + 42)?;
    let expr = eq(root(), lit(target)).bind(reader.dtype())?;
    let mask = reader
        .pruning_evaluation(&(0..total_rows as u64), &expr, Mask::new_true(total_rows))?
        .await?;
    assert!(
        mask.value(BLOOM_V2_BLOCK_ROWS + 42),
        "inserted value in block 1 must never be pruned"
    );
    assert!(
        !mask.value(0),
        "block 0 does not contain target and should be pruned by its coarse sub-block filter"
    );
    assert_eq!(
        counting.requests(),
        1,
        "strictly 1 segment lookup for the entire multi-block file"
    );

    // A second probe on the same reader (e.g., absent key or second split) reuses the cached
    // packed segment with 0 additional segment requests.
    let absent = eq(root(), lit(-999_i64)).bind(reader.dtype())?;
    let mask = reader
        .pruning_evaluation(&(0..total_rows as u64), &absent, Mask::new_true(total_rows))?
        .await?;
    assert!(
        mask.all_false(),
        "absent key rejected by file-level summary"
    );
    assert_eq!(
        counting.requests(),
        1,
        "subsequent probes on the same reader reuse the cached packed segment"
    );
    Ok(())
}

/// Legacy `wyrd.bloom.v1` layouts remain registered and readable alongside `wyrd.bloom.v2`.
#[tokio::test]
async fn test_bloom_v1_backwards_compatibility() -> VortexResult<()> {
    let session = new_session();
    let values = present_values();
    let array = column(Family::Int32, &values)?;
    let segments = TestSegments::default();
    let (ptr, eof) = SequenceId::root().split();
    let layout = WyrdBloomV1Strategy::new(
        7,
        0.01,
        Arc::new(ChunkedLayoutStrategy::new(FlatLayoutStrategy::default())),
    )?
    .write_stream(
        ArrayContext::empty().into(),
        Arc::new(segments.clone()),
        array.to_array_stream().sequenced(ptr),
        eof,
        &session,
    )
    .await?;
    assert_eq!(layout.encoding_id(), WyrdBloomV1.id());
    assert!(layout.as_opt::<WyrdBloomV1>().is_some());

    let mask_present = prune(
        &session,
        &layout,
        Arc::new(segments.clone()),
        eq(root(), lit(1i32)),
    )
    .await?;
    assert!(mask_present.value(2), "v1 reader keeps matching zone");

    let mask_absent = prune(
        &session,
        &layout,
        Arc::new(segments),
        eq(root(), lit(-1i32)),
    )
    .await?;
    assert!(mask_absent.all_false(), "v1 reader prunes absent value");
    Ok(())
}

/// The writer refuses a column type Bloom filters do not index.
#[tokio::test]
async fn test_unindexed_type_is_rejected() -> VortexResult<()> {
    let session = new_session();
    let floats = PrimitiveArray::from_iter([1.0f64, 2.0]).into_array();
    assert!(write(&session, floats).await.is_err());
    Ok(())
}

/// Returns the highest [`SegmentId`] referenced anywhere in `layout`'s subtree.
fn max_segment_id(layout: &LayoutRef) -> VortexResult<u32> {
    let mut max_id = layout
        .segment_ids()
        .into_iter()
        .map(|id| *id)
        .max()
        .unwrap_or(0);
    for child in layout.children()? {
        max_id = max_id.max(max_segment_id(&child)?);
    }
    Ok(max_id)
}

/// Runs a V2 planner-driven scan (`vortex::layout::scan::v2`) over `layout` with optional `filter`
/// and concatenates all output batches into a single [`ArrayRef`].
async fn scan_v2_column(
    session: &VortexSession,
    layout: &LayoutRef,
    segments: Arc<dyn SegmentSource>,
    filter: Option<Expression>,
) -> VortexResult<ArrayRef> {
    use futures_util::TryStreamExt;
    use vortex::io::session::RuntimeSessionExt;
    use vortex::layout::scan::v2::ScanBuilder as V2ScanBuilder;
    use vortex::layout::scan::v2::ScanFile;
    use vortex::layout::scan::v2::SegmentLocation;
    use vortex::scan::execution::driver::ScanDriver;

    let max_id = max_segment_id(layout)?;
    let locations: Arc<[SegmentLocation]> = (0..=max_id)
        .map(|id| SegmentLocation {
            offset: u64::from(id) * 16,
            length: 16,
            alignment: vortex::buffer::Alignment::of::<u8>(),
        })
        .collect();
    let file = ScanFile {
        layout: Arc::clone(layout),
        locations,
        segments,
        cache: None,
    };
    let bound_filter = filter.map(|expr| expr.bind(layout.dtype())).transpose()?;
    let builder = V2ScanBuilder::new(session.clone(), file).with_some_filter(bound_filter);
    let batches: Vec<ArrayRef> = ScanDriver::new(session.handle(), 1, true)
        .run(builder)
        .try_collect()
        .await?;
    Ok(ChunkedArray::try_new(batches, layout.dtype().clone())?.into_array())
}

/// Exceeding the sub-block memory budget omits per-block bitsets (`bitset_length == 0` with
/// `values > 0`) while retaining the file-level summary. V2 must keep those nonempty blocks after
/// the summary matches so equality and `IN` queries never drop matching rows.
#[tokio::test]
async fn test_bloom_v2_omitted_subblock_filters_under_budget_keep_matching_rows() -> VortexResult<()>
{
    let session = new_session();
    // With fpp = 1e-6, one full coarse block (262,144 distinct values) requires a 2 MiB bitset,
    // which exceeds `BLOOM_V2_MAX_PACKED_BYTES - PACKED_HEADER_BYTES - summary_initial_bytes`
    // and forces the writer to drop sub-block bitsets while retaining the file-level summary.
    let total_rows = BLOOM_V2_BLOCK_ROWS + 1;
    let values: Vec<i32> = (0..i32::try_from(total_rows)?).collect();
    let array = PrimitiveArray::from_iter(values).into_array();
    let segments = TestSegments::default();
    let (ptr, eof) = SequenceId::root().split();
    let layout = WyrdBloomStrategy::new(
        7,
        1e-6,
        Arc::new(ChunkedLayoutStrategy::new(FlatLayoutStrategy::default())),
    )?
    .write_stream(
        ArrayContext::empty().into(),
        Arc::new(segments.clone()),
        array.to_array_stream().sequenced(ptr),
        eof,
        &session,
    )
    .await?;

    let directory = indexed(&layout);
    assert!(
        directory.segment().is_some(),
        "file-level summary segment must be present"
    );
    assert_eq!(directory.blocks().len(), 2);
    assert!(
        directory
            .blocks()
            .iter()
            .all(|block| block.values > 0 && block.bitset_length == 0),
        "exceeding sub-block budget must produce nonempty blocks with omitted bitsets: {:?}",
        directory.blocks()
    );

    let last_val = i32::try_from(BLOOM_V2_BLOCK_ROWS)?;
    // Equality lookup in block 0.
    let eq_block0 = scan_v2_column(
        &session,
        &layout,
        Arc::new(segments.clone()),
        Some(eq(root(), lit(42_i32))),
    )
    .await?;
    assert_arrays_eq(
        &eq_block0,
        &PrimitiveArray::from_iter([42_i32]).into_array(),
        &mut session.create_execution_ctx(),
    );

    // Equality lookup in block 1.
    let eq_block1 = scan_v2_column(
        &session,
        &layout,
        Arc::new(segments.clone()),
        Some(eq(root(), lit(last_val))),
    )
    .await?;
    assert_arrays_eq(
        &eq_block1,
        &PrimitiveArray::from_iter([last_val]).into_array(),
        &mut session.create_execution_ctx(),
    );

    // IN-list spanning both blocks plus an absent key.
    let in_list = scan_v2_column(
        &session,
        &layout,
        Arc::new(segments.clone()),
        Some(list_contains(
            lit(Scalar::list(
                DType::Primitive(PType::I32, Nullability::NonNullable),
                vec![
                    Scalar::primitive(-1_i32, Nullability::NonNullable),
                    Scalar::primitive(42_i32, Nullability::NonNullable),
                    Scalar::primitive(last_val, Nullability::NonNullable),
                ],
                Nullability::NonNullable,
            )),
            root(),
        )),
    )
    .await?;
    assert_arrays_eq(
        &in_list,
        &PrimitiveArray::from_iter([42_i32, last_val]).into_array(),
        &mut session.create_execution_ctx(),
    );

    // Absent key is still rejected by the file-level summary.
    let absent = scan_v2_column(
        &session,
        &layout,
        Arc::new(segments),
        Some(eq(root(), lit(-999_i32))),
    )
    .await?;
    assert_eq!(absent.len(), 0);
    Ok(())
}

/// A truncated packed Bloom segment fails open in V2 (keeping rows for ordinary evaluation), while
/// actual missing-segment I/O errors continue to fail the scan.
#[tokio::test]
async fn test_bloom_v2_truncated_segment_fails_open() -> VortexResult<()> {
    struct Truncating(TestSegments, SegmentId);
    impl SegmentSource for Truncating {
        fn request(&self, id: SegmentId) -> SegmentFuture {
            let truncate = id == self.1;
            self.0
                .request(id)
                .map(move |buffer| {
                    let buffer = buffer?;
                    if !truncate {
                        return Ok(buffer);
                    }
                    let bytes = buffer.try_into_host_sync()?;
                    Ok(BufferHandle::new_host(ByteBuffer::copy_from(
                        &bytes.as_slice()[..bytes.len() - 1],
                    )))
                })
                .boxed()
        }
    }

    struct FailingIo(TestSegments, SegmentId);
    impl SegmentSource for FailingIo {
        fn request(&self, id: SegmentId) -> SegmentFuture {
            if id == self.1 {
                return futures_util::future::ready(Err(vortex::error::vortex_err!(
                    "simulated missing Bloom object"
                )))
                .boxed();
            }
            self.0.request(id)
        }
    }

    let (_, _, segments, test_segments, layout) = directory().await?;
    let session = new_session();

    // Truncated optional Bloom payload fails open and returns exact results for present & absent.
    let trunc_source = Arc::new(Truncating(test_segments.clone(), segments[0]));
    let present = scan_v2_column(
        &session,
        &layout,
        Arc::clone(&trunc_source) as Arc<dyn SegmentSource>,
        Some(eq(root(), lit(1_i32))),
    )
    .await?;
    assert_arrays_eq(
        &present,
        &PrimitiveArray::from_option_iter([Some(1_i32), Some(1_i32)]).into_array(),
        &mut session.create_execution_ctx(),
    );

    let absent = scan_v2_column(
        &session,
        &layout,
        trunc_source,
        Some(eq(root(), lit(-1_i32))),
    )
    .await?;
    assert_eq!(absent.len(), 0);

    // Real missing-object / I/O error is NOT swallowed as fail-open.
    let io_err_source = Arc::new(FailingIo(test_segments, segments[0]));
    let err = scan_v2_column(
        &session,
        &layout,
        io_err_source,
        Some(eq(root(), lit(-1_i32))),
    )
    .await;
    assert!(
        err.is_err(),
        "real I/O error fetching Bloom segment must propagate"
    );
    Ok(())
}

/// An `OR` over two nullable Bloom columns joins both columns' exclusions, so it returns the rows
/// either side matches, whether Bloom keeps or excludes the other side.
///
/// # Errors
///
/// Returns a Vortex error when the columns cannot be written or scanned.
///
/// # Panics
///
/// Panics when a scan returns other rows than those either side matches.
#[tokio::test]
async fn test_bloom_v2_or_across_nullable_columns_returns_matches_of_either() -> VortexResult<()> {
    use vortex::array::arrays::StructArray;
    use vortex::expr::get_item;
    use vortex::layout::layouts::table::TableStrategy;

    let session = new_session();
    let rows = StructArray::from_fields(&[
        ("a", column(Family::Utf8, &[Some(1), None, Some(3)])?),
        ("b", column(Family::Utf8, &[None, Some(20), Some(30)])?),
    ])?
    .into_array();
    let flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(FlatLayoutStrategy::default()));
    let bloom = Arc::new(WyrdBloomStrategy::new(7, 0.01, Arc::clone(&flat))?);
    let segments = TestSegments::default();
    let (ptr, eof) = SequenceId::root().split();
    let layout = TableStrategy::new(flat, bloom)
        .write_stream(
            ArrayContext::empty().into(),
            Arc::new(segments.clone()),
            rows.to_array_stream().sequenced(ptr),
            eof,
            &session,
        )
        .await?;

    for (a, b, expected) in [
        ("absent", "v20", 1..2),
        ("v3", "absent", 2..3),
        ("absent", "absent", 0..0),
    ] {
        let found = scan_v2_column(
            &session,
            &layout,
            Arc::new(segments.clone()),
            Some(or(
                eq(get_item("a", root()), lit(a)),
                eq(get_item("b", root()), lit(b)),
            )),
        )
        .await?;
        assert_arrays_eq(
            &found,
            &rows.slice(expected)?,
            &mut session.create_execution_ctx(),
        );
    }
    Ok(())
}
