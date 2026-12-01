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

/// Every refusal on Bifrost's bounded write and read journey over the Wyrd layouts
/// (`wyrd.variant.v1`, `wyrd.list.v1`, `wyrd.bloom.v1`) returns through `Result`.
///
/// It reads the process-wide count of refusals that unwound; nextest runs each test in its own
/// process, so no other test moves that count.
mod bounded_journey {
    use std::error::Error;
    use std::sync::Arc;
    use std::sync::atomic::AtomicIsize;
    use std::sync::atomic::Ordering;

    use arrow::array::StringArray;
    use arrow::datatypes::DataType;
    use arrow::datatypes::Field;
    use datafusion::functions_variant::get::VariantGetPath;
    use datafusion::functions_variant::get::VariantPathStep;
    use parquet_variant_compute::json_to_variant;
    use parquet_variant_compute::shred_variant;
    use vortex::VortexSessionDefault;
    use vortex::array::ArrayRef;
    use vortex::array::Canonical;
    use vortex::array::IntoArray;
    use vortex::array::VortexSessionExecute;
    use vortex::array::arrays::BoolArray;
    use vortex::array::arrays::ListArray;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::StructArray;
    use vortex::array::arrays::TemporalArray;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::arrays::struct_::StructArrayExt;
    use vortex::array::dtype::DType;
    use vortex::array::dtype::FieldNames;
    use vortex::array::dtype::FieldPath;
    use vortex::array::dtype::Nullability;
    use vortex::array::expr::BoundExpression;
    use vortex::array::extension::datetime::TimeUnit;
    use vortex::array::memory::MemorySessionExt;
    use vortex::array::scalar::Scalar;
    use vortex::array::stream::ArrayStreamExt;
    use vortex::array::validity::Validity;
    use vortex::arrow::ArrowSessionExt;
    use vortex::arrow::ExecuteArrowExt;
    use vortex::buffer::AllocationBudget;
    use vortex::buffer::AllocationError;
    use vortex::buffer::BudgetError;
    use vortex::buffer::Buffer;
    use vortex::buffer::ByteBuffer;
    use vortex::buffer::CapacityLease;
    use vortex::buffer::FixedBudget;
    use vortex::buffer::unwound_refusals;
    use vortex::encodings::parquet_variant::ParquetVariant;
    use vortex::error::VortexResult;
    use vortex::expr::ScalarFnExprExt;
    use vortex::expr::and;
    use vortex::expr::between;
    use vortex::expr::col;
    use vortex::expr::get_item;
    use vortex::expr::gt;
    use vortex::expr::is_not_null;
    use vortex::expr::list_contains;
    use vortex::expr::lit;
    use vortex::file::OpenOptionsSessionExt;
    use vortex::file::VortexFile;
    use vortex::file::WriteOptionsSessionExt;
    use vortex::functions::between::BetweenOptions;
    use vortex::functions::between::StrictComparison;
    use vortex::io::runtime::BlockingRuntime;
    use vortex::io::runtime::current::CurrentThreadRuntime;
    use vortex::layout::LayoutRef;
    use vortex::session::VortexSession;

    use crate::vortex::edition::BloomColumn;
    use crate::vortex::edition::wyrd_table_strategy;
    use crate::vortex::variant::get::WyrdVariantGet;
    use crate::vortex::variant::get::WyrdVariantGetOptions;
    use crate::vortex::{bounded_session, write_strategy_builder};

    /// A budget that admits the first `left` reservations and growths and refuses the rest, so a
    /// sweep over `left` refuses every charge point of the journey in turn.
    #[derive(Debug)]
    struct GateState {
        left: AtomicIsize,
        budget: Arc<FixedBudget>,
    }

    impl GateState {
        fn admit(&self, bytes: usize) -> Result<(), BudgetError> {
            if self.left.fetch_sub(1, Ordering::Relaxed) > 0 {
                Ok(())
            } else {
                Err(BudgetError::new(bytes, "gate closed"))
            }
        }
    }

    #[derive(Clone, Debug)]
    struct Gate(Arc<GateState>);

    impl AllocationBudget for Gate {
        fn try_reserve(&self, bytes: usize) -> Result<Box<dyn CapacityLease>, BudgetError> {
            self.0.admit(bytes)?;
            Ok(Box::new(GateLease {
                gate: Arc::clone(&self.0),
                lease: self.0.budget.try_reserve(bytes)?,
            }))
        }
    }

    struct GateLease {
        gate: Arc<GateState>,
        lease: Box<dyn CapacityLease>,
    }

    impl CapacityLease for GateLease {
        fn capacity(&self) -> usize {
            self.lease.capacity()
        }

        fn try_resize(&mut self, bytes: usize) -> Result<(), BudgetError> {
            if bytes > self.lease.capacity() {
                self.gate.admit(bytes)?;
            }
            self.lease.try_resize(bytes)
        }

        fn shrink_to(&mut self, bytes: usize) {
            self.lease.shrink_to(bytes);
        }
    }

    const ROWS: i64 = 5_000;

    fn struct_of(
        names: &[&'static str],
        fields: Vec<ArrayRef>,
        len: usize,
    ) -> VortexResult<ArrayRef> {
        Ok(
            StructArray::try_new(FieldNames::from(names), fields, len, Validity::NonNullable)?
                .into_array(),
        )
    }

    /// A list per row of `0..row % 4` elements taken from `elements`.
    fn lists(rows: i64, elements: ArrayRef) -> VortexResult<ArrayRef> {
        let mut offsets = vec![0i64];
        for row in 0..rows {
            offsets.push(offsets[offsets.len() - 1] + row % 4);
        }
        let mut ctx = VortexSession::default().create_execution_ctx();
        Ok(ListArray::try_new(
            elements.slice(0..usize::try_from(offsets[offsets.len() - 1])?)?,
            PrimitiveArray::from_iter(offsets).into_array(),
            Validity::NonNullable,
            &mut ctx,
        )?
        .into_array())
    }

    /// The `attributes` column: a Variant shredded on the keys Bifrost extracts, with a residual
    /// for the rest.
    fn attributes() -> VortexResult<ArrayRef> {
        let json = StringArray::from_iter((0..ROWS).map(|i| {
            (i % 9 != 0).then(|| {
                let label = if i % 4 == 0 {
                    format!(r#","label":"label-{}""#, i % 13)
                } else {
                    String::new()
                };
                format!(
                    r#"{{"count":{i},"score":{},"ok":{}{label},"nested":{{"values":[{i},{}]}}}}"#,
                    i as f64 / 8.0,
                    i % 5 == 0,
                    i * 3
                )
            })
        }));
        let shredding = DataType::Struct(
            vec![
                Field::new("count", DataType::Int64, true),
                Field::new("score", DataType::Float64, true),
                Field::new("ok", DataType::Boolean, true),
                Field::new("label", DataType::Utf8, true),
            ]
            .into(),
        );
        let variant = shred_variant(&json_to_variant(&(Arc::new(json) as _))?, &shredding)?;
        ParquetVariant::from_arrow_variant(&variant, &VortexSession::default().arrow())
    }

    /// The `time` value of `row`, in microseconds.
    fn time_us(row: i64) -> i64 {
        1_780_000_000_000_000 + row * 997
    }

    fn trace_id(row: i64) -> [u8; 16] {
        (u128::from(row.cast_unsigned()) * 0x9e37).to_be_bytes()
    }

    /// A Bifrost event row: the dtypes its tables write, with `attributes` as the Variant column.
    fn rows() -> VortexResult<ArrayRef> {
        let rows = ROWS;
        let len = usize::try_from(rows)?;
        let resource = struct_of(
            &["service", "tags"],
            vec![
                VarBinViewArray::from_iter_str((0..rows).map(|i| format!("svc-{}", i % 5)))
                    .into_array(),
                lists(
                    rows,
                    VarBinViewArray::from_iter_str(
                        (0..rows * 3).map(|i| format!("tag-{}", i % 17)),
                    )
                    .into_array(),
                )?,
            ],
            len,
        )?;
        Ok(StructArray::try_new(
            FieldNames::from([
                "time",
                "trace_id",
                "status",
                "attempt",
                "bytes",
                "duration",
                "payload",
                "resource",
                "attributes",
                "id",
                "delta",
                "name",
                "flag",
            ]),
            vec![
                TemporalArray::new_timestamp(
                    PrimitiveArray::new(
                        (0..rows).map(time_us).collect::<Buffer<i64>>(),
                        Validity::NonNullable,
                    )
                    .into_array(),
                    TimeUnit::Microseconds,
                    Some("UTC".into()),
                )
                .into_array(),
                VarBinViewArray::from_iter_bin((0..rows).map(trace_id)).into_array(),
                PrimitiveArray::from_iter((0..rows).map(|i| (i % 3) as i32)).into_array(),
                PrimitiveArray::from_iter((0..9u32).cycle().take(len)).into_array(),
                PrimitiveArray::from_iter((0..rows).map(|i| (i * 31).cast_unsigned())).into_array(),
                PrimitiveArray::from_iter((0..rows).map(|i| i as f64 * 0.25)).into_array(),
                VarBinViewArray::from_iter_nullable_bin((0..rows).map(|i| {
                    (i % 6 != 0)
                        .then(|| vec![0xab; usize::try_from(i % 40).expect("a small length")])
                }))
                .into_array(),
                resource,
                attributes()?,
                PrimitiveArray::new((0..rows).collect::<Buffer<i64>>(), Validity::NonNullable)
                    .into_array(),
                PrimitiveArray::from_option_iter(
                    (0..rows).map(|i| (i % 5 != 0).then_some(i * 3 - 5_000)),
                )
                .into_array(),
                VarBinViewArray::from_iter_nullable_str((0..rows).map(|i| {
                    (i % 11 != 0).then(|| {
                        format!(
                            "customer-{}-{}",
                            i % 97,
                            "x".repeat(usize::try_from(i % 29).expect("a small length"))
                        )
                    })
                }))
                .into_array(),
                BoolArray::from_iter((0..rows).map(|i| i % 3 == 0)).into_array(),
            ],
            len,
            Validity::NonNullable,
        )?
        .into_array())
    }

    /// An Oracle-style pushdown filter: a range, a comparison, set membership, a null test,
    /// Bloom-filtered trace ids and a Variant extraction.
    fn filter(file: &VortexFile) -> VortexResult<BoundExpression> {
        let trace_ids = Scalar::list(
            Arc::new(DType::Binary(Nullability::NonNullable)),
            (101..=1_100)
                .map(|row| {
                    Scalar::binary(
                        ByteBuffer::copy_from(trace_id(row)),
                        Nullability::NonNullable,
                    )
                })
                .collect(),
            Nullability::NonNullable,
        );
        let label = VariantGetPath::new(vec![VariantPathStep::Key("label".into())])
            .ok_or_else(|| vortex::error::vortex_err!("empty path"))?;
        and(
            and(
                and(
                    between(
                        col("id"),
                        lit(100i64),
                        lit(4_000i64),
                        BetweenOptions {
                            lower_strict: StrictComparison::NonStrict,
                            upper_strict: StrictComparison::Strict,
                        },
                    ),
                    gt(col("status"), lit(0i32)),
                ),
                and(
                    is_not_null(col("delta")),
                    list_contains(
                        lit(Scalar::list(
                            Arc::new(DType::Utf8(Nullability::NonNullable)),
                            vec!["svc-1".into(), "svc-3".into()],
                            Nullability::NonNullable,
                        )),
                        get_item("service", col("resource")),
                    ),
                ),
            ),
            and(
                list_contains(lit(trace_ids), col("trace_id")),
                is_not_null(
                    WyrdVariantGet
                        .new_expr(WyrdVariantGetOptions::new(label, true), [col("attributes")]),
                ),
            ),
        )
        .bind(file.dtype())
    }

    /// The encoding IDs of `layout` and its descendants.
    fn layout_ids(layout: &LayoutRef, ids: &mut Vec<String>) -> VortexResult<()> {
        ids.push(layout.encoding_id().to_string());
        for child in layout.children()? {
            layout_ids(&child, ids)?;
        }
        Ok(())
    }

    /// Write `array` with the Bifrost write strategy and a Bloom filter on `trace_id`, read it
    /// back through [`filter`], decode every column and export it to Arrow. Returns the rows read
    /// and the file's layout encoding IDs.
    async fn journey(
        session: &VortexSession,
        array: ArrayRef,
    ) -> VortexResult<(usize, Vec<String>)> {
        let bloom = BloomColumn::try_new(FieldPath::from_name("trace_id"), 2, 0.01)?;
        let strategy = write_strategy_builder(session)
            .with_table_customizer(move |table| wyrd_table_strategy(table, &[bloom]))
            .build();
        let mut bytes = Vec::new();
        session
            .write_options()
            .with_strategy(strategy)
            .write(&mut bytes, array.to_array_stream())
            .await?;
        let file = session.open_options().open_buffer(bytes)?;
        let mut ids = Vec::new();
        layout_ids(file.footer().layout(), &mut ids)?;
        let read = file
            .scan()?
            .with_filter(filter(&file)?)
            .into_array_stream()?
            .read_all_in(session.allocator())
            .await?;
        let mut ctx = session.create_execution_ctx();
        let fields = read
            .clone()
            .execute::<Canonical>(&mut ctx)?
            .into_struct()
            .iter_unmasked_fields()
            .map(|field| Ok(field.clone().execute::<Canonical>(&mut ctx)?.into_array()))
            .collect::<VortexResult<Vec<_>>>()?;
        drop(fields);
        let rows = read.len();
        drop(read.execute_arrow(None, &mut ctx)?);
        Ok((rows, ids))
    }

    fn is_budget_refusal(error: &(dyn Error + 'static)) -> bool {
        std::iter::successors(Some(error), |&error| error.source()).any(|error| {
            matches!(
                error.downcast_ref::<AllocationError>(),
                Some(AllocationError::Budget(_))
            )
        })
    }

    /// Run the journey under a budget that admits `0, 1, 2, ...` charges in turn, until it
    /// completes: each refusal returns as a budget error, unwinds nothing and leaks no charge.
    #[test]
    fn every_refusal_on_the_bounded_wyrd_journey_is_returned_not_unwound() -> VortexResult<()> {
        let array = rows()?;
        for admissions in 0.. {
            let gate = Gate(Arc::new(GateState {
                left: AtomicIsize::new(admissions),
                budget: FixedBudget::new(usize::MAX),
            }));
            let runtime = CurrentThreadRuntime::new();
            let session = bounded_session(Arc::new(gate.clone()), runtime.handle())?;
            let unwound = unwound_refusals();

            let result = runtime.block_on(journey(&session, array.clone()));

            assert_eq!(
                unwound_refusals(),
                unwound,
                "refusal after {admissions} admissions unwound instead of returning: {result:?}"
            );
            drop(session);
            assert_eq!(
                gate.0.budget.used(),
                0,
                "charge leaked after {admissions} admissions"
            );
            match result {
                Ok((rows, ids)) => {
                    assert!(rows > 0, "the filter selected no rows");
                    for id in ["wyrd.bloom.v1", "wyrd.list.v1", "wyrd.variant.v1"] {
                        assert!(
                            ids.iter().any(|written| written == id),
                            "{id} not in {ids:?}"
                        );
                    }
                    break;
                }
                Err(error) => assert!(
                    is_budget_refusal(&error),
                    "refusal after {admissions} admissions lost its type: {error}"
                ),
            }
        }
        Ok(())
    }
}
