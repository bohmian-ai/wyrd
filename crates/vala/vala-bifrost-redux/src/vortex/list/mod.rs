// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! `wyrd.list.v1`: a frozen copy of the `vortex.list` structural layout under its own ID.
//!
//! Upstream labels `vortex.list` experimental, so its wire contract may change. This copy
//! freezes the shape Wyrd writes: children `[elements, offsets]` followed by `validity` exactly
//! when the list is nullable. `offsets` has one more row than the list, is monotonic and lies
//! within the elements; the reader checks both before it builds a list. Any change to the shape
//! needs a new layout ID.

mod expr;
mod reader;
pub mod writer;

use std::sync::Arc;

use reader::ListReader;
use vortex::array::ProstMetadata;
use vortex::array::dtype::DType;
use vortex::array::dtype::Nullability;
use vortex::array::dtype::PType;
use vortex::error::VortexResult;
use vortex::error::vortex_bail;
use vortex::error::vortex_ensure;
use vortex::error::vortex_ensure_eq;
use vortex::error::vortex_err;
use vortex::error::vortex_panic;
use vortex::layout::Layout;
use vortex::layout::LayoutChildType;
use vortex::layout::LayoutDeserializeArgs;
use vortex::layout::LayoutId;
use vortex::layout::LayoutParts;
use vortex::layout::LayoutReaderContext;
use vortex::layout::LayoutReaderRef;
use vortex::layout::LayoutRef;
use vortex::layout::VTable;
use vortex::layout::layout_children;
use vortex::layout::segments::SegmentSource;
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;

/// Child index of the elements layout.
pub const ELEMENTS_CHILD_INDEX: usize = 0;
/// Child index of the offsets layout.
pub const OFFSETS_CHILD_INDEX: usize = 1;
/// Child index of the validity layout, present exactly when the list dtype is nullable.
pub const VALIDITY_CHILD_INDEX: usize = 2;
/// Number of children for a non-nullable list.
pub const NUM_CHILDREN_NON_NULLABLE: usize = 2;

/// The `wyrd.list.v1` layout vtable.
#[derive(Clone, Debug)]
pub struct WyrdList;

/// `wyrd.list.v1`-specific data.
#[derive(Clone, Debug)]
pub struct ListData {
    offsets_ptype: PType,
}

/// A list layout shredded into elements, offsets, and optional validity children.
pub type WyrdListLayout = Layout<WyrdList>;

impl VTable for WyrdList {
    type LayoutData = ListData;
    type Metadata = ProstMetadata<ListLayoutMetadata>;

    fn id(&self) -> LayoutId {
        static ID: CachedId = CachedId::new("wyrd.list.v1");
        *ID
    }

    fn metadata(layout: &Layout<Self>) -> Self::Metadata {
        ProstMetadata(ListLayoutMetadata::new(layout.offsets_ptype))
    }

    fn deserialize(
        &self,
        args: &LayoutDeserializeArgs<'_>,
        metadata: &ListLayoutMetadata,
    ) -> VortexResult<Self::LayoutData> {
        let offsets_ptype = metadata.get_offsets_ptype()?;
        let elements_dtype = args
            .dtype
            .as_list_element_opt()
            .ok_or_else(|| vortex_err!("ListLayout requires a List dtype, got {}", args.dtype))?;
        // Trailing children are reserved for ones that readers may ignore; see `ListLayoutMetadata`.
        let required_children = required_children(args.dtype);
        vortex_ensure!(
            args.children.nchildren() >= required_children,
            "ListLayout of dtype {} expects at least {required_children} children, got {}",
            args.dtype,
            args.children.nchildren()
        );
        args.children.child(ELEMENTS_CHILD_INDEX, elements_dtype)?;
        let offsets_dtype = DType::Primitive(offsets_ptype, Nullability::NonNullable);
        let offsets = args.children.child(OFFSETS_CHILD_INDEX, &offsets_dtype)?;
        let offsets_row_count = args.row_count.checked_add(1).ok_or_else(|| {
            vortex_err!(
                "ListLayout row count {} overflows its offsets row count",
                args.row_count
            )
        })?;
        vortex_ensure_eq!(
            offsets.row_count(),
            offsets_row_count,
            "List offsets must have one more row than the list"
        );
        if args.dtype.is_nullable() {
            let validity = args
                .children
                .child(VALIDITY_CHILD_INDEX, &DType::Bool(Nullability::NonNullable))?;
            vortex_ensure_eq!(
                validity.row_count(),
                args.row_count,
                "List validity row count does not match parent"
            );
        }
        Ok(ListData { offsets_ptype })
    }

    fn nslots(_layout: &Layout<Self>) -> usize {
        // Elements, offsets, and an always-slotted (optionally present) validity child.
        VALIDITY_CHILD_INDEX + 1
    }

    fn slot_to_child(layout: &Layout<Self>, slot: usize) -> Option<usize> {
        match slot {
            ELEMENTS_CHILD_INDEX | OFFSETS_CHILD_INDEX => Some(slot),
            VALIDITY_CHILD_INDEX => layout.dtype().is_nullable().then_some(VALIDITY_CHILD_INDEX),
            _ => None,
        }
    }

    fn child_dtype(layout: &Layout<Self>, idx: usize) -> VortexResult<DType> {
        match idx {
            ELEMENTS_CHILD_INDEX => layout
                .dtype()
                .as_list_element_opt()
                .map(|dtype| dtype.as_ref().clone())
                .ok_or_else(|| vortex_err!("ListLayout requires a List dtype")),
            OFFSETS_CHILD_INDEX => Ok(DType::Primitive(
                layout.offsets_ptype,
                Nullability::NonNullable,
            )),
            VALIDITY_CHILD_INDEX if layout.dtype().is_nullable() => {
                Ok(DType::Bool(Nullability::NonNullable))
            }
            _ => vortex_bail!("Invalid child index {idx} for ListLayout"),
        }
    }

    fn child_type(layout: &Layout<Self>, idx: usize) -> LayoutChildType {
        match idx {
            ELEMENTS_CHILD_INDEX => LayoutChildType::Auxiliary("elements".into()),
            OFFSETS_CHILD_INDEX => LayoutChildType::Auxiliary("offsets".into()),
            VALIDITY_CHILD_INDEX if layout.dtype().is_nullable() => {
                LayoutChildType::Auxiliary("validity".into())
            }
            _ => vortex_panic!("Invalid child index {idx} for ListLayout"),
        }
    }

    fn new_reader(
        layout: &Layout<Self>,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<LayoutReaderRef> {
        Ok(Arc::new(ListReader::try_new(
            layout.clone(),
            name,
            segment_source,
            session.clone(),
            ctx,
        )?))
    }
}

/// Construct a `wyrd.list.v1` layout from its children; `validity` is present exactly when `dtype`
/// is nullable.
pub fn new_list_layout(
    dtype: DType,
    elements: LayoutRef,
    offsets: LayoutRef,
    validity: Option<LayoutRef>,
) -> WyrdListLayout {
    let row_count = offsets.row_count().saturating_sub(1);
    let offsets_ptype = offsets.dtype().as_ptype();
    let mut children = vec![elements, offsets];
    children.extend(validity);
    LayoutParts::new(
        WyrdList,
        dtype,
        row_count,
        Vec::new(),
        layout_children(children),
        ListData { offsets_ptype },
    )
    .into_typed()
}

/// The elements child of a `wyrd.list.v1` layout.
pub(crate) fn elements(layout: &WyrdListLayout) -> VortexResult<LayoutRef> {
    layout.children().child(
        ELEMENTS_CHILD_INDEX,
        &WyrdList::child_dtype(layout, ELEMENTS_CHILD_INDEX)?,
    )
}

/// The offsets child of a `wyrd.list.v1` layout.
pub(crate) fn offsets(layout: &WyrdListLayout) -> VortexResult<LayoutRef> {
    layout.children().child(
        OFFSETS_CHILD_INDEX,
        &WyrdList::child_dtype(layout, OFFSETS_CHILD_INDEX)?,
    )
}

/// The validity child of a `wyrd.list.v1` layout, present exactly when the list is nullable.
pub(crate) fn validity(layout: &WyrdListLayout) -> VortexResult<Option<LayoutRef>> {
    layout.slot(VALIDITY_CHILD_INDEX)
}

/// The number of children the wire contract defines for a list of `dtype`.
fn required_children(dtype: &DType) -> usize {
    NUM_CHILDREN_NON_NULLABLE + usize::from(dtype.is_nullable())
}

/// Serialized metadata for the `wyrd.list.v1` layout.
///
/// The children are `[elements, offsets]`, followed by a `validity` child exactly when the list
/// dtype is nullable, so every child's position depends only on the dtype:
///
/// - `elements` has the list's element dtype.
/// - `offsets` is a non-nullable integer column of `offsets_ptype` with one more row than the
///   list. Its values index into `elements`.
/// - `validity` is a non-nullable boolean column with one row per list, `true` for valid rows.
///
/// Readers require at least that many children and ignore any that follow. A later writer may
/// append a child under this ID only if reading without it still yields the same values, such as
/// a statistic or an index. A child or metadata field that changes the decoded values needs a new
/// layout ID. Nothing is located relative to the end of the children.
#[derive(prost::Message)]
pub struct ListLayoutMetadata {
    /// The integer [`PType`] of the `offsets` child.
    #[prost(int32, tag = "1")]
    offsets_ptype: i32,
}

impl ListLayoutMetadata {
    /// Metadata for a list layout whose `offsets` child has integer type `offsets_ptype`.
    pub fn new(offsets_ptype: PType) -> Self {
        Self {
            offsets_ptype: offsets_ptype as i32,
        }
    }

    fn get_offsets_ptype(&self) -> VortexResult<PType> {
        let ptype = PType::try_from(self.offsets_ptype).map_err(|_| {
            vortex_err!(
                "ListLayoutMetadata offsets_ptype must be a known PType, got {}",
                self.offsets_ptype
            )
        })?;
        vortex_ensure!(
            ptype.is_int(),
            "ListLayoutMetadata offsets_ptype must be an integer, got {ptype}"
        );
        Ok(ptype)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::vortex::test_session::TestSegments;
    use crate::vortex::test_session::assert_arrays_eq;
    use prost::Message;
    use vortex::array::ArrayContext;
    use vortex::array::ArrayRef;
    use vortex::array::IntoArray;
    use vortex::array::MaskFuture;
    use vortex::array::VortexSessionExecute;
    use vortex::array::arrays::BoolArray;
    use vortex::array::arrays::ListArray;
    use vortex::array::dtype::DType;
    use vortex::array::dtype::Nullability;
    use vortex::array::dtype::PType;
    use vortex::array::validity::Validity;
    use vortex::buffer::buffer;
    use vortex::error::VortexResult;
    use vortex::expr::root;
    use vortex::functions::expr::list_length;
    use vortex::io::session::RuntimeSessionExt;
    use vortex::layout::LayoutBuildContext;
    use vortex::layout::LayoutDeserialization;
    use vortex::layout::LayoutPlugin;
    use vortex::layout::LayoutReaderContext;
    use vortex::layout::LayoutRef;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layout_children;
    use vortex::layout::layouts::flat::FlatLayout;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::segments::SegmentId;
    use vortex::layout::segments::SegmentSource;
    use vortex::layout::sequence::SequenceId;
    use vortex::layout::sequence::SequentialArrayStreamExt;
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use vortex::session::registry::ReadContext;

    use super::ListLayoutMetadata;
    use super::WyrdList;
    use super::new_list_layout;
    use crate::vortex::list::writer::WyrdListStrategy;
    use crate::vortex::test_session::SESSION;
    use crate::vortex::test_session::new_session;

    fn list_dtype(nullability: Nullability) -> DType {
        DType::List(
            Arc::new(DType::Primitive(PType::I32, Nullability::NonNullable)),
            nullability,
        )
    }

    fn u64_offsets_metadata() -> Vec<u8> {
        ListLayoutMetadata::new(PType::U64).encode_to_vec()
    }

    /// A flat layout that is only deserialized, never read.
    fn flat(row_count: u64, dtype: DType) -> LayoutRef {
        FlatLayout::new(row_count, dtype, SegmentId::from(0), ReadContext::new([])).into_layout()
    }

    /// Children for a three-row list of `i32` with five elements and `u64` offsets.
    fn three_row_children(nullability: Nullability) -> Vec<LayoutRef> {
        let mut children = vec![
            flat(5, DType::Primitive(PType::I32, Nullability::NonNullable)),
            flat(4, DType::Primitive(PType::U64, Nullability::NonNullable)),
        ];
        if nullability.is_nullable() {
            children.push(flat(3, DType::Bool(Nullability::NonNullable)));
        }
        children
    }

    fn deserialize(
        session: &VortexSession,
        dtype: &DType,
        row_count: u64,
        metadata: &[u8],
        children: Vec<LayoutRef>,
    ) -> VortexResult<LayoutRef> {
        let children = layout_children(children);
        let read_ctx = ReadContext::new([]);
        let build_ctx = LayoutBuildContext {
            session,
            array_read_ctx: &read_ctx,
        };
        LayoutPlugin::deserialize(
            &WyrdList,
            LayoutDeserialization {
                serialized_id: LayoutPlugin::id(&WyrdList),
                dtype,
                row_count,
                metadata,
                segment_ids: vec![],
                children: children.as_ref(),
            },
            &build_ctx,
        )
    }

    fn assert_deserialize_err(
        dtype: &DType,
        row_count: u64,
        metadata: &[u8],
        children: Vec<LayoutRef>,
        message: &str,
    ) {
        let result = deserialize(&SESSION, dtype, row_count, metadata, children);
        assert!(
            result
                .as_ref()
                .is_err_and(|err| err.to_string().contains(message)),
            "expected an error containing {message:?}, got {result:?}"
        );
    }

    fn list_array(nullability: Nullability) -> VortexResult<ArrayRef> {
        let validity = match nullability {
            Nullability::NonNullable => Validity::NonNullable,
            Nullability::Nullable => {
                Validity::Array(BoolArray::from_iter([true, false, true]).into_array())
            }
        };
        let mut ctx = SESSION.create_execution_ctx();
        Ok(ListArray::try_new(
            buffer![1i32, 2, 3, 4, 5].into_array(),
            buffer![0u32, 2, 4, 5].into_array(),
            validity,
            &mut ctx,
        )?
        .into_array())
    }

    async fn write(
        session: &VortexSession,
        array: ArrayRef,
    ) -> VortexResult<(Arc<dyn SegmentSource>, LayoutRef)> {
        let segments = Arc::new(TestSegments::default());
        let segment_source: Arc<dyn SegmentSource> = Arc::<TestSegments>::clone(&segments);
        let (ptr, eof) = SequenceId::root().split();
        let stream = array.to_array_stream().sequenced(ptr);
        let layout = WyrdListStrategy::default()
            .write_stream(ArrayContext::empty().into(), segments, stream, eof, session)
            .await?;
        Ok((segment_source, layout))
    }

    async fn read_all(
        session: &VortexSession,
        layout: &LayoutRef,
        segments: Arc<dyn SegmentSource>,
    ) -> VortexResult<ArrayRef> {
        let reader =
            layout.new_reader("".into(), segments, session, &LayoutReaderContext::new())?;
        let row_count = layout.row_count();
        let expr = root().bind(reader.dtype())?;
        reader
            .projection_evaluation(
                &(0..row_count),
                &expr,
                MaskFuture::new_true(usize::try_from(row_count)?),
            )?
            .await
    }

    async fn test_deserialize_round_trip_case(nullability: Nullability) -> VortexResult<()> {
        let session = new_session().with_tokio();
        let array = list_array(nullability)?;
        let (segments, written) = write(&session, array.clone()).await?;

        let layout = deserialize(
            &session,
            written.dtype(),
            written.row_count(),
            &written.metadata(),
            written.children()?,
        )?;
        assert_eq!(layout.nchildren(), written.nchildren());

        let read = read_all(&session, &layout, segments).await?;
        let mut ctx = session.create_execution_ctx();
        assert_arrays_eq(&read, &array, &mut ctx);
        Ok(())
    }

    #[tokio::test]
    async fn test_deserialize_round_trip() -> VortexResult<()> {
        // non_nullable
        test_deserialize_round_trip_case(Nullability::NonNullable).await?;
        // nullable
        test_deserialize_round_trip_case(Nullability::Nullable).await?;
        Ok(())
    }

    /// A later writer may append children that readers can ignore, such as an index.
    async fn test_deserialize_ignores_trailing_children_case(
        nullability: Nullability,
    ) -> VortexResult<()> {
        let session = new_session().with_tokio();
        let array = list_array(nullability)?;
        let (segments, written) = write(&session, array.clone()).await?;

        let mut children = written.children()?;
        let required_children = children.len();
        children.push(flat(
            1,
            DType::Primitive(PType::U64, Nullability::NonNullable),
        ));
        let layout = deserialize(
            &session,
            written.dtype(),
            written.row_count(),
            &written.metadata(),
            children,
        )?;
        assert_eq!(layout.nchildren(), required_children + 1);
        assert_eq!(layout.children()?.len(), required_children);

        let read = read_all(&session, &layout, segments).await?;
        let mut ctx = session.create_execution_ctx();
        assert_arrays_eq(&read, &array, &mut ctx);
        Ok(())
    }

    #[tokio::test]
    async fn test_deserialize_ignores_trailing_children() -> VortexResult<()> {
        // non_nullable
        test_deserialize_ignores_trailing_children_case(Nullability::NonNullable).await?;
        // nullable
        test_deserialize_ignores_trailing_children_case(Nullability::Nullable).await?;
        Ok(())
    }

    #[test]
    fn test_deserialize_rejects_unknown_offsets_ptype() -> VortexResult<()> {
        let metadata = ListLayoutMetadata { offsets_ptype: 11 }.encode_to_vec();
        assert_deserialize_err(
            &list_dtype(Nullability::NonNullable),
            3,
            &metadata,
            three_row_children(Nullability::NonNullable),
            "ListLayoutMetadata offsets_ptype must be a known PType, got 11",
        );

        assert_eq!(
            ListLayoutMetadata::new(PType::U32).get_offsets_ptype()?,
            PType::U32
        );
        Ok(())
    }

    #[test]
    fn test_deserialize_rejects_non_integer_offsets_ptype() {
        let metadata = ListLayoutMetadata::new(PType::F32).encode_to_vec();
        let mut children = three_row_children(Nullability::NonNullable);
        children[1] = flat(4, DType::Primitive(PType::F32, Nullability::NonNullable));
        assert_deserialize_err(
            &list_dtype(Nullability::NonNullable),
            3,
            &metadata,
            children,
            "ListLayoutMetadata offsets_ptype must be an integer, got f32",
        );
    }

    #[test]
    fn test_deserialize_rejects_non_list_dtype() {
        assert_deserialize_err(
            &DType::Primitive(PType::I32, Nullability::NonNullable),
            3,
            &u64_offsets_metadata(),
            three_row_children(Nullability::NonNullable),
            "ListLayout requires a List dtype",
        );
    }

    fn test_deserialize_rejects_missing_children_case(nullability: Nullability, nchildren: usize) {
        let mut children = three_row_children(nullability);
        children.truncate(nchildren);
        assert_deserialize_err(
            &list_dtype(nullability),
            3,
            &u64_offsets_metadata(),
            children,
            "expects at least",
        );
    }

    #[test]
    fn test_deserialize_rejects_missing_children() {
        // non_nullable_without_offsets
        test_deserialize_rejects_missing_children_case(Nullability::NonNullable, 1);
        // nullable_without_validity
        test_deserialize_rejects_missing_children_case(Nullability::Nullable, 2);
    }

    fn test_deserialize_rejects_wrong_child_dtype_case(idx: usize, dtype: DType) {
        let mut children = three_row_children(Nullability::Nullable);
        let row_count = children[idx].row_count();
        children[idx] = flat(row_count, dtype);
        assert_deserialize_err(
            &list_dtype(Nullability::Nullable),
            3,
            &u64_offsets_metadata(),
            children,
            "Child dtype mismatch",
        );
    }

    #[test]
    fn test_deserialize_rejects_wrong_child_dtype() {
        // elements
        test_deserialize_rejects_wrong_child_dtype_case(
            0,
            DType::Primitive(PType::I64, Nullability::NonNullable),
        );
        // offsets_other_than_metadata
        test_deserialize_rejects_wrong_child_dtype_case(
            1,
            DType::Primitive(PType::U32, Nullability::NonNullable),
        );
        // nullable_validity
        test_deserialize_rejects_wrong_child_dtype_case(2, DType::Bool(Nullability::Nullable));
    }

    /// The children hold four offsets, which only fit a three-row list.
    fn test_deserialize_rejects_offsets_row_count_case(row_count: u64, message: &str) {
        assert_deserialize_err(
            &list_dtype(Nullability::NonNullable),
            row_count,
            &u64_offsets_metadata(),
            three_row_children(Nullability::NonNullable),
            message,
        );
    }

    #[test]
    fn test_deserialize_rejects_offsets_row_count() {
        // too_few_offsets
        test_deserialize_rejects_offsets_row_count_case(
            4,
            "List offsets must have one more row than the list",
        );
        // too_many_offsets
        test_deserialize_rejects_offsets_row_count_case(
            2,
            "List offsets must have one more row than the list",
        );
        // overflow
        test_deserialize_rejects_offsets_row_count_case(
            u64::MAX,
            "overflows its offsets row count",
        );
    }

    #[test]
    fn test_deserialize_rejects_validity_row_count() {
        let mut children = three_row_children(Nullability::Nullable);
        children[2] = flat(2, DType::Bool(Nullability::NonNullable));
        assert_deserialize_err(
            &list_dtype(Nullability::Nullable),
            3,
            &u64_offsets_metadata(),
            children,
            "List validity row count does not match parent",
        );
    }

    /// Write `array` as a flat layout into `segments`.
    async fn write_flat(
        session: &VortexSession,
        segments: &Arc<TestSegments>,
        array: ArrayRef,
    ) -> VortexResult<LayoutRef> {
        let (ptr, eof) = SequenceId::root().split();
        let stream = array.to_array_stream().sequenced(ptr);
        FlatLayoutStrategy::default()
            .write_stream(
                ArrayContext::empty().into(),
                Arc::<TestSegments>::clone(segments),
                stream,
                eof,
                session,
            )
            .await
    }

    /// A file is untrusted: offsets that are unsorted or point past the elements must fail the
    /// read on every path that uses them, instead of building an invalid list.
    async fn test_read_rejects_corrupt_offsets_case(
        offsets: vortex::buffer::Buffer<u64>,
        message: &str,
    ) -> VortexResult<()> {
        let session = new_session().with_tokio();
        let segments = Arc::new(TestSegments::default());
        let elements =
            write_flat(&session, &segments, buffer![1i32, 2, 3, 4, 5].into_array()).await?;
        let offsets = write_flat(&session, &segments, offsets.into_array()).await?;
        let layout = new_list_layout(
            list_dtype(Nullability::NonNullable),
            elements,
            offsets,
            None,
        )
        .into_layout();
        let reader = layout.new_reader(
            "".into(),
            Arc::<TestSegments>::clone(&segments),
            &session,
            &LayoutReaderContext::new(),
        )?;
        let full = root().bind(reader.dtype())?;
        let lengths = list_length(root()).bind(reader.dtype())?;
        let reads = [
            reader.projection_evaluation(&(0..3), &full, MaskFuture::new_true(3))?,
            reader.projection_evaluation(
                &(0..3),
                &full,
                MaskFuture::ready(Mask::from_iter([false, true, true])),
            )?,
            reader.projection_evaluation(&(0..3), &lengths, MaskFuture::new_true(3))?,
        ];
        for read in reads {
            let result = read.await;
            assert!(
                result
                    .as_ref()
                    .is_err_and(|err| err.to_string().contains(message)),
                "expected an error containing {message:?}, got {result:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_read_rejects_corrupt_offsets() -> VortexResult<()> {
        // unsorted
        test_read_rejects_corrupt_offsets_case(buffer![0u64, 3, 2, 5], "must be sorted").await?;
        // beyond_elements
        test_read_rejects_corrupt_offsets_case(buffer![0u64, 2, 4, 9], "beyond the 5 element rows")
            .await?;
        Ok(())
    }
}
