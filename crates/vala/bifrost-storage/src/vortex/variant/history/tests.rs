//! Behavior of building and replaying shared histories.
//!
//! Expected frames, sharing and sizes are worked out here from the fixture text and plain Zstd,
//! never from what the builder reports about itself.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use arrow::array::{Array, ArrayRef, AsArray, BinaryArray, StructArray};
use arrow::buffer::{BooleanBuffer, Buffer, NullBuffer, OffsetBuffer, ScalarBuffer};
use arrow::datatypes::ToByteSlice;
use bytes::Bytes;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, MemoryReservation};
use parquet_variant::{EMPTY_VARIANT_METADATA_BYTES, Variant, VariantBuilder};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_queue::variant::{EncodedVariant, VariantColumnBuilder};
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::vala::api::VARIANT_MAX_ENCODED_BYTES;
use wyrd_types::variant::variant_storage_fields;

use super::budget::{Budget, Meter, Stop};
use super::frames::{
    COMPRESSOR_BYTES, DECOMPRESSOR_BYTES, DecodedFrames, FRAME_BYTES, FrameDecoder, FrameEncoder,
    Live,
};
use super::json::JsonArray;
use super::native::{Canonical, Cell, Cuts, Growing, Hole, Source};
use super::ordinary::Column;
use super::region::{OpenRegion, RowInput, SharedRegion};
use super::replay::{ColumnOut, ReplayScratch, Replayer};
use super::{
    HistoryBinding, HistoryBuilder, HistoryClass, HistoryColumn, HistoryEncoding, HistoryError,
    HistoryPart, HistoryRows, HistoryScope, HistorySegment, Region, Stored,
};
use crate::catalog::table_ref::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::resources::memory::TrackedReservation;

/// Enough for every fixture in one region.
const AMPLE: usize = 128 << 20;
/// Field identity of the first column.
const FIELD: i32 = 7;
/// A class the source assigns to tool results.
const TOOL: HistoryClass = HistoryClass(9);

/// A pool with room for one [`AMPLE`] grant.
fn new_pool() -> Arc<dyn MemoryPool> {
    Arc::new(GreedyMemoryPool::new(AMPLE))
}

/// A reservation holding `bytes` of `pool`, as a caller hands to a build or replay.
///
/// # Panics
///
/// Panics when `pool` has less than `bytes` left.
fn grant(pool: &Arc<dyn MemoryPool>, bytes: usize) -> TrackedReservation {
    let mut grant = TrackedReservation::new("history", pool);
    grant.try_grow(bytes).expect("the pool holds the grant");
    grant
}

/// A pool that watches what is still going on whenever an operation gives bytes back.
#[derive(Debug)]
struct Watched {
    /// The pool that does the accounting.
    pool: GreedyMemoryPool,
    /// Set once bytes came back while replay scratch was still allocated.
    early: AtomicBool,
    /// Cancelled when bytes come back, which is after an operation's last unit of work.
    cancel: CancellationToken,
}

impl Watched {
    /// A pool like [`new_pool`] that cancels `cancel` on its first shrink.
    fn new(cancel: &CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            pool: GreedyMemoryPool::new(AMPLE),
            early: AtomicBool::new(false),
            cancel: cancel.clone(),
        })
    }
}

impl fmt::Display for Watched {
    /// Name the pool in reservation errors.
    ///
    /// # Errors
    ///
    /// Returns the formatter's error.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl MemoryPool for Watched {
    /// Name of this pool.
    fn name(&self) -> &'static str {
        "watched"
    }

    /// Grow the inner pool unconditionally.
    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.pool.grow(reservation, additional);
    }

    /// Record whether scratch is still alive, signal the cancellation and shrink the inner pool.
    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.early.fetch_or(Live::count() > 0, Ordering::Relaxed);
        self.cancel.cancel();
        self.pool.shrink(reservation, shrink);
    }

    /// Grow the inner pool.
    ///
    /// # Errors
    ///
    /// Returns the inner pool's error when it is full.
    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        self.pool.try_grow(reservation, additional)
    }

    /// Bytes reserved in the inner pool.
    fn reserved(&self) -> usize {
        self.pool.reserved()
    }
}

/// A native binding at `path` of the first column.
fn native(path: &[&str]) -> HistoryBinding {
    HistoryBinding {
        field_id: FIELD,
        path: path.iter().map(ToString::to_string).collect(),
        encoding: HistoryEncoding::Native,
    }
}

/// A binding to JSON array text at `path` of the first column.
fn json_text(path: &[&str]) -> HistoryBinding {
    HistoryBinding {
        encoding: HistoryEncoding::JsonText,
        ..native(path)
    }
}

/// The scope of every fixture, with a chosen access boundary.
fn scope(access: String) -> Arc<HistoryScope> {
    Arc::new(HistoryScope {
        tenant: DataTenantId::SYSTEM_OWNER,
        table: TableRef::new(BifrostNamespace::Gateway, "calls"),
        output: Uuid::nil(),
        access,
    })
}

/// A builder for `bindings` in one fixed scope.
fn builder(bindings: &[HistoryBinding]) -> HistoryBuilder {
    let scope = scope("deployment-1".to_owned());
    HistoryBuilder::new((*scope).clone(), bindings.to_vec())
}

/// One Variant column holding `rows`.
///
/// # Panics
///
/// Panics when a row is not a valid Variant.
fn column(rows: &[Value]) -> ArrayRef {
    let mut column = VariantColumnBuilder::with_capacity(rows.len());
    for row in rows {
        column.append(&EncodedVariant::from_json(row).expect("fixture is a Variant"));
    }
    column.finish()
}

/// Bytes of an input buffer that show whether anything still holds them.
struct Owned<T> {
    /// The buffer's content.
    values: Vec<T>,
    /// Dropped with the last reference to the buffer or to any slice of it.
    _alive: Arc<()>,
}

impl<T> AsRef<[u8]> for Owned<T>
where
    [T]: ToByteSlice,
{
    /// The content as Arrow reads it.
    fn as_ref(&self) -> &[u8] {
        self.values.as_slice().to_byte_slice()
    }
}

/// A copy of `values` sharing no buffer with it, and a handle that outlives the copy only while
/// something retains one of its buffers.
fn tracked(values: &ArrayRef) -> (ArrayRef, Weak<()>) {
    /// Copy `values` into a buffer that holds `alive`.
    fn copy<T>(values: &[T], alive: &Arc<()>) -> Buffer
    where
        T: Copy + Send + Sync + 'static,
        [T]: ToByteSlice,
    {
        Buffer::from(Bytes::from_owner(Owned {
            values: values.to_vec(),
            _alive: Arc::clone(alive),
        }))
    }
    let alive = Arc::new(());
    let storage = values.as_struct();
    let children = storage.columns().iter().map(|child| -> ArrayRef {
        let child = child.as_binary::<i32>();
        let ends = ScalarBuffer::from(copy::<i32>(child.offsets(), &alive));
        let bytes = copy(child.value_data(), &alive);
        Arc::new(BinaryArray::new(OffsetBuffer::new(ends), bytes, None))
    });
    let nulls = storage.nulls().map(|nulls| {
        let bits = copy(nulls.buffer().as_slice(), &alive);
        NullBuffer::new(BooleanBuffer::new(bits, nulls.offset(), nulls.len()))
    });
    let copy = StructArray::new(variant_storage_fields(), children.collect(), nulls);
    (Arc::new(copy), Arc::downgrade(&alive))
}

/// One row of bytes that no validating builder has seen.
fn raw_row(metadata: &[u8], value: &[u8]) -> ArrayRef {
    let child = |bytes| -> ArrayRef { Arc::new(BinaryArray::from_vec(vec![bytes])) };
    Arc::new(StructArray::new(
        variant_storage_fields(),
        vec![child(metadata), child(value)],
        None,
    ))
}

/// Build one column with `granted` bytes.
///
/// # Errors
///
/// Returns the errors of [`HistoryBuilder::build`].
///
/// # Panics
///
/// Panics when `granted` exceeds [`AMPLE`].
fn build_with(
    builder: &HistoryBuilder,
    values: &ArrayRef,
    parts: &[HistoryPart],
    granted: usize,
) -> Result<HistorySegment, HistoryError> {
    let columns = [HistoryColumn {
        field_id: FIELD,
        values,
    }];
    let grant = grant(&new_pool(), granted);
    builder.build(&columns, parts, grant, &CancellationToken::new())
}

/// Build one column in the fixed scope with an ample grant.
///
/// # Panics
///
/// Panics when the build fails.
fn build(bindings: &[HistoryBinding], values: &ArrayRef, parts: &[HistoryPart]) -> HistorySegment {
    build_with(&builder(bindings), values, parts, AMPLE).expect("the build is ample")
}

/// Replay `rows` with an ample grant.
///
/// # Errors
///
/// Returns the errors of [`HistorySegment::replay`].
fn replay(segment: &HistorySegment, rows: &[usize]) -> Result<HistoryRows, HistoryError> {
    segment.replay(rows, grant(&new_pool(), AMPLE), &CancellationToken::new())
}

/// The first column of `rows` as one array.
///
/// # Panics
///
/// Panics when the rows were split over several arrays.
fn only(rows: &HistoryRows) -> &ArrayRef {
    let Some([array]) = rows.columns().next() else {
        panic!("expected one array");
    };
    array
}

/// The value of one row, or `None` for a null row.
///
/// # Panics
///
/// Panics when the row does not hold a valid Variant.
fn cell(column: &ArrayRef, row: usize) -> Option<Variant<'_, '_>> {
    let storage = column.as_struct();
    storage.is_valid(row).then(|| {
        Variant::try_new(
            storage.column(0).as_binary::<i32>().value(row),
            storage.column(1).as_binary::<i32>().value(row),
        )
        .expect("the row is a valid Variant")
    })
}

/// Replay every row together and each alone, comparing native values with `expected`.
///
/// # Panics
///
/// Panics when a row does not replay or differs.
fn assert_replays(segment: &HistorySegment, expected: &ArrayRef) {
    let all: Vec<usize> = (0..expected.len()).collect();
    let rows = replay(segment, &all).expect("every row replays");
    for row in all {
        assert_eq!(cell(only(&rows), row), cell(expected, row), "row {row}");
        let alone = replay(segment, &[row]).expect("the row replays");
        assert_eq!(
            cell(only(&alone), 0),
            cell(expected, row),
            "row {row} alone"
        );
    }
}

/// Reproducible text that Zstd cannot reduce much and that no other `seed` repeats.
///
/// # Panics
///
/// Never panics: six bits always index the alphabet.
fn varied(seed: u64, len: usize) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789 .";
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(LETTERS[usize::try_from(state >> 58).expect("six bits")])
        })
        .collect()
}

/// Every frame's address and content, decoded with plain Zstd.
///
/// # Panics
///
/// Panics when a frame does not decode.
fn frames(segment: &HistorySegment) -> Vec<(*const u8, Vec<u8>)> {
    segment
        .regions
        .iter()
        .flat_map(|region| match &region.stored {
            Stored::Ordinary(stored) => stored.frames.iter(),
            Stored::Shared(stored) => stored.frames.iter(),
        })
        .map(|frame| {
            let content = zstd::bulk::decompress(&frame.bytes, 1 << 20).expect("a Zstd frame");
            (frame.bytes.as_ptr(), content)
        })
        .collect()
}

/// Times `needle` occurs in `haystack`.
fn count(haystack: &[u8], needle: &str) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle.as_bytes())
        .count()
}

/// Times `text` occurs in the segment's frames, also where it runs from one into the next.
///
/// # Panics
///
/// Panics when a frame does not decode.
fn stored(segment: &HistorySegment, text: &str) -> usize {
    let contents: Vec<Vec<u8>> = frames(segment)
        .into_iter()
        .map(|(_, content)| content)
        .collect();
    count(&contents.concat(), text)
}

/// Every byte a segment of one shared region allocates, summed without its own accounting.
///
/// The region is taken apart field by field, so a new allocation cannot go unnoticed.
///
/// # Panics
///
/// Panics when the segment is not one shared region.
fn retained(segment: &HistorySegment) -> usize {
    let SharedRegion {
        frames,
        blobs,
        pieces,
        element_ends,
        nodes,
        terminals,
        cells,
    } = shared(segment);
    let scope = &segment.scope;
    // The scope is shared with its builder behind two reference counts.
    let scope =
        16 + size_of::<HistoryScope>() + scope.access.capacity() + scope.table.name.capacity();
    // Frame headers are 24 bytes, positions and prefix nodes 12, row ends 8 and references 4.
    scope
        + size_of::<Region>()
        + frames
            .iter()
            .map(|frame| 24 + frame.bytes.len())
            .sum::<usize>()
        + 12 * (blobs.len() + cells.len() + nodes.len())
        + 8 * terminals.len()
        + 4 * (pieces.len() + element_ends.len())
}

/// The only region of `segment`, which must be shared.
///
/// # Panics
///
/// Panics when the segment has another shape.
fn shared(segment: &HistorySegment) -> &SharedRegion {
    match &*segment.regions {
        [
            Region {
                stored: Stored::Shared(region),
                ..
            },
        ] => region,
        regions => panic!("expected one shared region, found {regions:?}"),
    }
}

/// Elements in the shared array of each row and binding, found by following parents.
fn lengths(region: &SharedRegion) -> Vec<usize> {
    let node = |id: u32| region.nodes.get(id as usize);
    region
        .terminals
        .iter()
        .map(|end| std::iter::successors(node(end.node), |last| node(last.parent)).count())
        .collect()
}

/// Four rows whose array under `wrap` grows by one large element each.
///
/// The repeats are further apart than one frame, so ordinary compression cannot remove them.
fn growing(wrap: impl Fn(Vec<Value>) -> Value) -> ArrayRef {
    let elements: Vec<Value> = (0..4)
        .map(|index| json!({"role": "user", "content": varied(index, 20_000)}))
        .collect();
    let rows: Vec<Value> = (1..=4).map(|end| wrap(elements[..end].to_vec())).collect();
    column(&rows)
}

/// Every declared source shape reuses its elements and reopens after the input is gone, while
/// the same values under an undeclared path stay ordinary.
///
/// # Panics
///
/// Panics when a shape is not shared, does not replay, or keeps an input buffer alive.
#[test]
fn declared_shapes_share_and_replay() {
    let shapes: [(HistoryBinding, ArrayRef); 6] = [
        (
            native(&["messages"]),
            growing(|list| json!({"model": "m", "messages": list})),
        ),
        (
            native(&["contents"]),
            growing(|list| json!({"contents": list})),
        ),
        (
            native(&["input"]),
            growing(|list| json!({"input": list, "store": false})),
        ),
        (
            json_text(&["gen_ai.input.messages"]),
            growing(|list| json!({"gen_ai.input.messages": Value::from(list).to_string()})),
        ),
        (
            native(&["steps"]),
            growing(|list| json!({"steps": list, "run": 4})),
        ),
        (native(&[]), growing(Value::from)),
    ];
    for (binding, values) in shapes {
        let (input, alive) = tracked(&values);
        let segment = build(std::slice::from_ref(&binding), &input, &[]);
        assert_eq!(segment.shared_rows(), 4, "{:?}", binding.path);
        assert_eq!(
            stored(&segment, &varied(0, 20_000)),
            1,
            "{:?}",
            binding.path
        );
        drop(input);
        assert!(alive.upgrade().is_none(), "{:?}", binding.path);
        assert_replays(&segment, &values);

        let undeclared = build(&[native(&["elsewhere"])], &values, &[]);
        assert_eq!(undeclared.shared_rows(), 0, "{:?}", binding.path);
        assert_replays(&undeclared, &values);
    }
}

/// A gateway's scalar input is not parsed for a native binding, however much it looks like JSON.
///
/// # Panics
///
/// Panics when the text is shared or changed.
#[test]
fn json_looking_text_stays_ordinary_under_a_native_binding() {
    let values = growing(|list| json!({"input": Value::from(list).to_string()}));
    let segment = build(&[native(&["input"])], &values, &[]);
    assert_eq!(segment.shared_rows(), 0);
    assert_replays(&segment, &values);
}

/// One column with two bindings keeps every kind of absence apart, restores JSON text byte for
/// byte and stores shared values once beside one residual per row.
///
/// # Panics
///
/// Panics when a row changes, a shared value is kept twice, or anything beyond the counted
/// allocations or the input itself stays alive.
#[test]
fn two_bindings_share_one_residual() {
    let step = varied(1, 40_000);
    let message = varied(2, 40_000);
    // Spacing, escapes, key order and number spellings a parser would normalize.
    let text = format!(
        "[ {{\"b\":1.0e+2 , \"a\":\"\\u0041\\n\"}},\t{{\"content\":\"{message}\"}},1E400, [ ] ]\n"
    );
    let row = |steps: Value, text: Value| json!({"steps": steps, "k.v": text, "note": "unrelated"});
    let rows = [
        row(json!([{"out": step}, 1]), json!(text)),
        row(json!([{"out": step}, 1, null]), json!(text)),
        row(json!([]), json!("[]")),
        row(Value::Null, Value::Null),
        json!({"note": "unrelated"}),
        row(json!([{"out": step}]), json!("[1,{\"unfinished\": tru")),
        row(json!({"not": "an array"}), json!(7)),
        row(json!("[1,2]"), json!(text)),
        Value::Null,
    ];
    let mut values = VariantColumnBuilder::with_capacity(rows.len() + 1);
    for row in &rows {
        values.append(&EncodedVariant::from_json(row).expect("fixture is a Variant"));
    }
    values.append_null();
    let values = values.finish();
    let (input, alive) = tracked(&values);
    let segment = build(&[native(&["steps"]), json_text(&["k.v"])], &input, &[]);
    drop(input);
    // With no input buffer alive, every copy is in the frames or in an allocation counted here.
    assert!(alive.upgrade().is_none());
    assert_eq!(segment.retained_bytes(), retained(&segment));

    // The valid start of the unfinished text is not kept: whatever is stored, some row reaches.
    let region = shared(&segment);
    assert!((0_u32..).zip(&region.nodes).all(|(id, _)| {
        region.terminals.iter().any(|end| end.node == id)
            || region.nodes.iter().any(|node| node.parent == id)
    }));
    assert_eq!(stored(&segment, &step), 1);
    assert_eq!(stored(&segment, &message), 1);
    assert_eq!(stored(&segment, "unrelated"), 8);
    // Only the first two rows and the text of row seven and the steps of row five are shared.
    assert_eq!(
        lengths(shared(&segment)),
        [2, 4, 3, 4, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 4, 0, 0, 0, 0]
    );
    assert_replays(&segment, &values);
    let reopened = replay(&segment, &[0]).expect("the row replays");
    let value = cell(only(&reopened), 0).expect("the row is present");
    let restored = value.get_object_field("k.v").expect("the text is present");
    assert_eq!(restored.as_string(), Some(text.as_str()));
}

/// A malformed value, a number Wyrd does not store or fields claiming the same bytes fail the
/// build even when no binding looks at them, exactly where the ingest validator refuses them.
/// So does a path declared twice.
///
/// # Panics
///
/// Panics when the build or the ingest validator judges a value differently than expected.
#[test]
fn invalid_variant_fails_the_build() {
    let valid = EncodedVariant::from_json(&json!({"a": ["b"]})).expect("fixture is a Variant");
    let mut value = valid.value().to_vec();
    value.truncate(value.len() - 1);
    let twice = builder(&[native(&["a"]), json_text(&["a"])]);
    let declared = build_with(&twice, &column(&[json!({"a": []})]), &[], AMPLE);
    assert!(matches!(declared, Err(HistoryError::InvalidInput(_))));
    // A numeric primitive is its type id, a scale for decimals, then little-endian bytes.
    let number = |id: u8, scale: Option<u8>, bytes: &[u8]| {
        let mut value = vec![id << 2];
        value.extend(scale);
        value.extend_from_slice(bytes);
        value
    };
    let decimal = |scale, integer: i128| number(10, Some(scale), &integer.to_le_bytes());
    let above = i128::from(u64::MAX);
    // Objects with the fields `a` and `b` at the given offsets into `fields`.
    let names = [0x11, 2, 0, 1, 2, b'a', b'b'];
    let object = |a: u8, b: u8, fields: &[u8]| {
        let end = u8::try_from(fields.len()).expect("the fields are short");
        [&[2, 2, 0, 1, a, b, end], fields].concat()
    };
    // A long string of NUL text, any byte of which also reads as a null value.
    let string = [&[16 << 2, 100, 0, 0, 0][..], &[0; 101]].concat();
    let empty = EMPTY_VARIANT_METADATA_BYTES;
    let cases: [(&[u8], Vec<u8>, bool); 13] = [
        (valid.metadata(), value, false),
        (empty, number(8, Some(0), &1_i32.to_le_bytes()), false),
        (empty, number(9, Some(0), &1_i64.to_le_bytes()), false),
        (empty, decimal(0, i128::from(i64::MAX)), false),
        (empty, decimal(0, above + 1), false),
        (empty, decimal(1, above), false),
        (empty, decimal(0, above), true),
        (empty, number(7, None, &f64::NAN.to_le_bytes()), false),
        (empty, number(14, None, &f32::INFINITY.to_le_bytes()), false),
        (empty, number(7, None, &1.5_f64.to_le_bytes()), true),
        // Both fields name one null, one field lies inside the other, and neither.
        (&names, object(0, 0, &[0, 0]), false),
        (&names, object(0, 90, &string), false),
        (&names, object(1, 0, &[0, 0]), true),
    ];
    for (metadata, value, accepted) in cases {
        let ingest = EncodedVariant::from_bytes(metadata, &value);
        assert_eq!(ingest.is_ok(), accepted, "{value:?}");
        let built = build_with(&builder(&[]), &raw_row(metadata, &value), &[], AMPLE);
        match built {
            Ok(_) => assert!(accepted, "{value:?}"),
            Err(HistoryError::InvalidVariant {
                field_id: FIELD,
                row: 0,
            }) => assert!(!accepted, "{value:?}"),
            Err(error) => panic!("unexpected failure: {error}"),
        }
    }
}

/// A value that replay could push past the format's size limit is not shared, and one already
/// past it is refused.
///
/// # Panics
///
/// Panics when either side of the limit is treated like the other or a value changes.
#[test]
fn values_at_the_size_limit_are_never_rebuilt_larger() {
    let limit = usize::try_from(VARIANT_MAX_ENCODED_BYTES).expect("the limit fits memory");
    let element = varied(8, limit / 2);
    let value = |len: usize| json!({"m": [&element[..len], &element[..len]]});
    let encoded = |len| {
        let value = EncodedVariant::from_json(&value(len)).expect("fixture is a Variant");
        value.encoded_bytes()
    };
    let overhead = encoded(1 << 20) - (2 << 20);
    let longest = (limit - overhead) / 2;
    assert!(limit - encoded(longest) < 2);
    for (len, shared_rows) in [(longest, 0), (longest - 2, 1)] {
        let values = column(&[value(len)]);
        let segment = build(&[native(&["m"])], &values, &[]);
        assert_eq!(segment.shared_rows(), shared_rows);
        assert_eq!(
            cell(only(&replay(&segment, &[0]).expect("the row replays")), 0),
            cell(&values, 0)
        );
    }
    let mut oversized = VariantBuilder::new();
    oversized.append_value(varied(9, limit).as_str());
    let (metadata, value) = oversized.finish();
    let failed = build_with(&builder(&[]), &raw_row(&metadata, &value), &[], AMPLE);
    assert!(matches!(failed, Err(HistoryError::InvalidVariant { .. })));
}

/// Where the `nth` occurrence of `text` is in the value bytes of `row`.
///
/// # Panics
///
/// Panics when the row holds fewer occurrences.
fn text_range(values: &ArrayRef, row: usize, text: &str, nth: usize) -> std::ops::Range<usize> {
    let value = values.as_struct().column(1).as_binary::<i32>().value(row);
    let at = value
        .windows(text.len())
        .enumerate()
        .filter(|(_, window)| *window == text.as_bytes())
        .nth(nth)
        .expect("the row holds the text")
        .0;
    at..at + text.len()
}

/// The long native string `text` of `row`, five-byte header included, as a part of the first
/// binding.
///
/// # Panics
///
/// Panics when the row does not hold the text.
fn part(values: &ArrayRef, row: usize, text: &str, class: HistoryClass) -> HistoryPart {
    let text = text_range(values, row, text, 0);
    HistoryPart {
        row,
        binding: 0,
        range: text.start - 5..text.end,
        class,
    }
}

/// A tool result supplied as a part is stored once across a retry under a new id and a user
/// envelope, in frames of its own, and every call keeps its identity and order.
///
/// # Panics
///
/// Panics when the result is stored again, shares a frame, is split without parts, or parts
/// that match no value are accepted.
#[test]
fn tool_result_is_shared_across_envelopes_and_kept_out_of_other_frames() {
    let result = varied(3, 50_000);
    let question = varied(4, 30_000);
    let call = |id: &str| json!({"id": id, "name": "search", "arguments": "{\"q\":\"x\"}"});
    let ask = json!({"role": "user", "content": question});
    let calls = json!({"role": "assistant", "tool_calls": [call("call-1"), call("call-2")]});
    let other = json!({"role": "tool", "tool_call_id": "call-2", "content": "[REDACTED]"});
    let answer = |id: &str| json!({"role": "tool", "tool_call_id": id, "content": result});
    let nested = json!({"role": "user", "content": [
        {"type": "image", "source": {"object": "sha256:ab", "media_type": "image/png"}},
        {"type": "tool_result", "tool_use_id": "call-4", "content": result},
    ]});
    let request = |messages: Value| json!({"model": "m", "messages": messages});
    let values = column(&[
        request(json!([ask])),
        request(json!([ask, calls, other, answer("call-1")])),
        request(json!([ask, calls, other, answer("call-3")])),
        request(json!([ask, nested])),
    ]);
    let binding = [native(&["messages"])];
    let parts: Vec<HistoryPart> = (1..4)
        .map(|row| part(&values, row, &result, TOOL))
        .collect();

    let classified = build(&binding, &values, &parts);
    assert_replays(&classified, &values);
    assert_eq!(classified.shared_rows(), 4);
    assert_eq!(stored(&classified, &result), 1);
    for (_, content) in frames(&classified) {
        if count(&content, &result) > 0 {
            // A five-byte string header and the text are all this frame may hold.
            assert_eq!(content.len(), result.len() + 5);
        }
    }

    // Without parts the three messages around the result differ, so nothing may be split off.
    let restricted = build(&binding, &values, &[]);
    assert_replays(&restricted, &values);
    assert_eq!(stored(&restricted, &result), 3);
    assert_eq!(stored(&restricted, &question), 1);

    let mut crossing = parts.clone();
    crossing[0].range.end += 1;
    let mut outside = parts;
    outside[0].range = 0..1;
    for invalid in [crossing, outside] {
        let failed = build_with(&builder(&binding), &values, &invalid, AMPLE);
        assert!(matches!(failed, Err(HistoryError::InvalidParts)));
    }
}

/// Identical bytes are stored again for every path, column, class and part split.
///
/// # Panics
///
/// Panics when bytes are shared across one of these boundaries.
#[test]
fn identical_bytes_stay_apart_across_boundaries() {
    let text = varied(5, 40_000);
    let element = json!({"content": text});
    let twice = vec![json!({"x": [element], "y": [element]}); 2];
    let values = column(&twice);

    // Equal bytes under two paths hash alike once every hash collides.
    for hash_mask in [u64::MAX, 0] {
        let mut builder = builder(&[native(&["x"]), native(&["y"])]);
        builder.hash_mask = hash_mask;
        let paths = build_with(&builder, &values, &[], AMPLE).expect("the build is ample");
        assert_eq!((paths.shared_rows(), stored(&paths, &text)), (2, 2));
        assert_eq!(shared(&paths).nodes.len(), 2);
        assert_replays(&paths, &values);
    }

    let mut second = native(&["x"]);
    second.field_id = FIELD + 1;
    let columns = [FIELD, FIELD + 1].map(|field_id| HistoryColumn {
        field_id,
        values: &values,
    });
    let one_path = column(&vec![json!({"x": [element]}); 2]);
    let columns = columns.map(|column| HistoryColumn {
        values: &one_path,
        ..column
    });
    let fields = builder(&[native(&["x"]), second])
        .build(
            &columns,
            &[],
            grant(&new_pool(), AMPLE),
            &CancellationToken::new(),
        )
        .expect("the build is ample");
    assert_eq!((fields.shared_rows(), stored(&fields, &text)), (2, 2));

    // Two rows each: no parts, one ordinary-text class, the tool class, and two half parts.
    let source = Value::from(vec![element]).to_string();
    let values = column(&vec![json!({"x": source}); 8]);
    let whole = |row, class| HistoryPart {
        row,
        binding: 0,
        range: text_range(&values, row, &text, 0),
        class,
    };
    let mut parts: Vec<HistoryPart> = Vec::new();
    for (row, class) in [
        (2, HistoryClass(1)),
        (3, HistoryClass(1)),
        (4, TOOL),
        (5, TOOL),
    ] {
        parts.push(whole(row, class));
    }
    for row in [6, 7] {
        let part = whole(row, HistoryClass::RESTRICTED);
        let middle = part.range.start + 3_000;
        let (mut left, mut right) = (part.clone(), part);
        left.range.end = middle;
        right.range.start = middle;
        parts.extend([left, right]);
    }
    let classes = build(&[json_text(&["x"])], &values, &parts);
    assert_eq!(classes.shared_rows(), 8);
    assert_eq!(shared(&classes).element_ends.len(), 4);
    assert_eq!(shared(&classes).nodes.len(), 4);
    assert_eq!(stored(&classes, &text[..3_000]), 4);
    assert_replays(&classes, &values);
}

/// Bytes of two classes never share a frame, and bytes that are the same in a native and a JSON
/// array are stored for each.
///
/// # Panics
///
/// Panics when classes are framed together, encodings share bytes or a row changes.
#[test]
fn classes_and_encodings_stay_apart() {
    let text = varied(5, 40_000);
    // Texts far smaller than a frame, which only their classes keep apart.
    let secrets = [("first-secret", HistoryClass(1)), ("second-secret", TOOL)];
    let source = json!([{"a": secrets[0].0, "b": secrets[1].0, "content": text}]).to_string();
    let values = column(&vec![json!({"x": source}); 3]);
    let parts: Vec<HistoryPart> = (0..3)
        .flat_map(|row| secrets.map(|(secret, class)| (row, secret, class)))
        .map(|(row, secret, class)| HistoryPart {
            row,
            binding: 0,
            range: text_range(&values, row, secret, 0),
            class,
        })
        .collect();
    let separated = build(&[json_text(&["x"])], &values, &parts);
    assert_eq!(separated.shared_rows(), 3);
    for (secret, _) in secrets {
        let holding: Vec<Vec<u8>> = frames(&separated)
            .into_iter()
            .map(|(_, content)| content)
            .filter(|content| count(content, secret) > 0)
            .collect();
        assert_eq!(holding, [secret.as_bytes()]);
    }
    assert_replays(&separated, &values);

    // A native string of twelve bytes starts with the header `1`, so this JSON text has the same
    // bytes as the native element.
    let both = "1abcdefghijkl";
    let values = column(&vec![
        json!({"n": [text, both[1..]], "t": json!([text, both]).to_string()});
        6
    ]);
    let parts: Vec<HistoryPart> = (0..6)
        .map(|row| HistoryPart {
            row,
            binding: 1,
            range: text_range(&values, row, both, 1),
            class: HistoryClass::RESTRICTED,
        })
        .collect();
    let mut colliding = builder(&[native(&["n"]), json_text(&["t"])]);
    colliding.hash_mask = 0;
    let encodings = build_with(&colliding, &values, &parts, AMPLE).expect("the build is ample");
    assert_eq!(encodings.shared_rows(), 6);
    assert_eq!(stored(&encodings, both), 2);
    assert_replays(&encodings, &values);
}

/// Equal native values share under different dictionaries, and unequal names, types and
/// spellings stay apart when every hash collides.
///
/// # Panics
///
/// Panics when equal values are stored twice, unequal ones are merged or a value changes.
#[test]
fn sharing_compares_resolved_values_not_hashes() {
    let text = varied(6, 40_000);
    let large = json!({"zeta": text, "alpha": {"zeta": 1, "beta": [true, null]}});
    // The extra names shift every dictionary id and widen ids and offsets past one byte.
    let crowd: serde_json::Map<String, Value> = (0..300)
        .map(|index| (format!("aa{index:03}"), json!(index)))
        .collect();
    let mut crowded = Value::Object(crowd);
    crowded["messages"] = json!([large, {"a": 1}, {"b": 1}, 1.5]);
    let plain = json!({"messages": [large, {"a": 1}, {"b": 1}, "1"]});

    let mut typed = VariantBuilder::new();
    let mut list = typed.new_list();
    for value in [Variant::Int8(1), Variant::Int16(1), Variant::Double(1.0)] {
        list.append_value(value);
    }
    list.finish();
    let typed = EncodedVariant::from_builder(typed).expect("fixture is a Variant");
    let mut deep = json!(1);
    for _ in 0..62 {
        deep = json!([deep]);
    }

    let mut rows = VariantColumnBuilder::with_capacity(5);
    for row in [&plain, &crowded, &json!({"messages": [large, deep]})] {
        rows.append(&EncodedVariant::from_json(row).expect("fixture is a Variant"));
    }
    let messages = rows.finish();
    let segment = build(&[native(&["messages"])], &messages, &[]);
    assert_eq!((segment.shared_rows(), stored(&segment, &text)), (3, 1));

    let mut colliding = builder(&[native(&["messages"])]);
    colliding.hash_mask = 0;
    let collided = build_with(&colliding, &messages, &[], AMPLE).expect("the build is ample");
    assert_replays(&collided, &messages);
    assert_eq!(collided.retained_bytes(), segment.retained_bytes());

    let mut root = VariantColumnBuilder::with_capacity(4);
    let shared_root = EncodedVariant::from_json(&json!([large])).expect("fixture is a Variant");
    for row in [&shared_root, &shared_root, &typed, &typed] {
        root.append(row);
    }
    let root = root.finish();
    let mut colliding = builder(&[native(&[])]);
    colliding.hash_mask = 0;
    let types = build_with(&colliding, &root, &[], AMPLE).expect("the build is ample");
    assert_eq!(shared(&types).element_ends.len(), 4);
    assert_replays(&types, &root);
}

/// The branching rows `A, AB, ABC, ABD, BD, AB`, with C a large tool result.
struct Branches {
    /// Text of A, B, C and D.
    letters: [String; 4],
    /// The rows.
    values: ArrayRef,
    /// The rows built.
    segment: HistorySegment,
}

impl Branches {
    /// Build the rows into one shared region.
    ///
    /// # Panics
    ///
    /// Panics when the fixture does not build.
    fn new() -> Self {
        let letters = [4_000, 4_000, 20_000, 100_000]
            .into_iter()
            .zip(10..)
            .map(|(len, seed)| varied(seed, len))
            .collect::<Vec<_>>();
        let letters: [String; 4] = letters.try_into().expect("four letters");
        let rows: Vec<Value> = [&[0][..], &[0, 1], &[0, 1, 2], &[0, 1, 3], &[1, 3], &[0, 1]]
            .into_iter()
            .enumerate()
            .map(|(row, order)| {
                let list: Vec<&String> = order.iter().map(|letter| &letters[*letter]).collect();
                json!({"messages": list, "row": format!("row-{row}")})
            })
            .collect();
        let values = column(&rows);
        let tool = part(&values, 2, &letters[2], TOOL);
        let segment = build(&[native(&["messages"])], &values, &[tool]);
        Self {
            letters,
            values,
            segment,
        }
    }

    /// Frames that hold any of `texts`, in stored order.
    ///
    /// # Panics
    ///
    /// Panics when a frame does not decode.
    fn holding(&self, texts: &[&str]) -> Vec<*const u8> {
        frames(&self.segment)
            .into_iter()
            .filter(|(_, content)| {
                texts.iter().any(|text| {
                    // A frame holds the start of the text or, for a text spanning frames,
                    // starts inside it.
                    let head = &text[..text.len().min(64)];
                    let inside = std::str::from_utf8(&content[..content.len().min(64)]);
                    count(content, head) > 0
                        || inside.is_ok_and(|inside| inside.len() == 64 && text.contains(inside))
                })
            })
            .map(|(address, _)| address)
            .collect()
    }
}

/// Reading rows decodes exactly the frames their own values are in, once each, and assembles no
/// other value from them.
///
/// # Panics
///
/// Panics when a frame is decoded needlessly or twice, or a sibling is followed.
#[test]
fn replay_decodes_only_the_selected_branches() {
    let branches = Branches::new();
    let [a, b, c, d] = branches.letters.each_ref().map(String::as_str);
    let region = shared(&branches.segment);
    assert_eq!(region.element_ends.len(), 4);
    // A, AB, ABC, ABD, B and BD. Both rows AB end at the inner node that ABC and ABD go on from.
    assert_eq!(region.nodes.len(), 6);
    assert_eq!(lengths(region), [1, 2, 3, 3, 2, 2]);
    let ends: Vec<u32> = region.terminals.iter().map(|end| end.node).collect();
    assert_eq!(ends[1], ends[5]);
    for longer in [2, 3] {
        assert_eq!(region.nodes[ends[longer] as usize].parent, ends[1]);
    }
    let with_b = (0..6)
        .filter(|row| {
            let rows = replay(&branches.segment, &[*row]).expect("the row replays");
            let values = only(&rows).as_struct().column(1).clone();
            count(values.as_binary::<i32>().value(0), b) == 1
        })
        .count();
    assert_eq!(with_b, 5);
    assert_replays(&branches.segment, &branches.values);

    let read = |rows: &[usize]| {
        replay(&branches.segment, rows)
            .expect("the rows replay")
            .decoder_calls
    };
    let both = branches.holding(&[a, b, "row-1", "row-5"]);
    assert_eq!(read(&[1, 5]), both);
    let only_c = branches.holding(&[c]);
    let only_d = branches.holding(&[d]);
    assert_eq!((only_c.len(), only_d.len()), (1, 2));
    assert!(
        both.iter()
            .all(|frame| !only_c.contains(frame) && !only_d.contains(frame))
    );
    assert_eq!(read(&[2]), branches.holding(&[a, b, c, "row-2"]));
    assert_eq!(read(&[3]), branches.holding(&[a, b, d, "row-3"]));

    // A and B share a frame, so reading A alone decodes B too, but only A's node, element and
    // part are followed, once to find the frames and once to rebuild the row. The rows AB
    // together follow four of each twice.
    let (with_a, with_b) = (branches.holding(&[a]), branches.holding(&[b]));
    assert_eq!((with_a.len(), &with_a), (1, &with_b));
    let references = |rows: &[usize]| {
        let rows = replay(&branches.segment, rows).expect("the rows replay");
        rows.references_visited()
    };
    assert!(read(&[0]).contains(&with_b[0]));
    assert_eq!((references(&[0]), references(&[1, 5])), (6, 24));
}

/// A selection or stored reference that is out of range fails the whole read, and damage to one
/// branch leaves the others readable. A position past its own frame is refused even when the
/// next frame could supply the bytes.
///
/// # Panics
///
/// Panics when damage goes unnoticed or an undamaged row does not replay.
#[test]
fn damaged_branches_fail_without_partial_rows() {
    let damage = |apply: fn(&mut SharedRegion)| {
        let mut branches = Branches::new();
        let Stored::Shared(region) = &mut branches.segment.regions[0].stored else {
            panic!("the branches are shared");
        };
        apply(region);
        for rows in [&[2][..], &[1, 2]] {
            // Little more than the rows need, so an endless walk runs out of room at once.
            let grant = grant(&new_pool(), 512 * 1024);
            let read = branches
                .segment
                .replay(rows, grant, &CancellationToken::new());
            assert!(matches!(read, Err(HistoryError::Corrupt)));
        }
        replay(&branches.segment, &[1, 5]).expect("the undamaged rows replay");
    };
    // Row ABC ends at the third node, whose element, part and frame belong to it alone.
    damage(|region| region.terminals[2].node = 40);
    damage(|region| region.terminals[2].node = u32::MAX);
    damage(|region| region.nodes[2].element = 40);
    damage(|region| region.nodes[2].parent = 40);
    damage(|region| region.nodes[2].parent = 2);
    // ABC and ABD follow each other.
    damage(|region| (region.nodes[2].parent, region.nodes[3].parent) = (3, 2));
    damage(|region| region.pieces[5] = 40);
    damage(|region| region.blobs[2].len += 1);
    damage(|region| region.blobs[2].frame = 40);
    damage(|region| region.frames[region.blobs[2].frame as usize].raw_len = 65_537);
    damage(|region| {
        let frame = &mut region.frames[region.blobs[2].frame as usize];
        frame.bytes = frame.bytes[..frame.bytes.len() / 2].into();
    });

    let branches = Branches::new();
    for rows in [&[6][..], &[1, 1], &[2, 1]] {
        assert!(matches!(
            replay(&branches.segment, rows),
            Err(HistoryError::InvalidSelection)
        ));
    }

    // An unshared region reads its frames through the same check.
    let mut ordinary = build(&[], &branches.values, &[]);
    replay(&ordinary, &[0]).expect("the undamaged row replays");
    let Stored::Ordinary(region) = &mut ordinary.regions[0].stored else {
        panic!("nothing is declared");
    };
    region.frames[0].raw_len = 65_537;
    assert!(matches!(
        replay(&ordinary, &[0]),
        Err(HistoryError::Corrupt)
    ));

    // Two JSON elements in neighboring frames; any bytes would do for the first one.
    let [a, b] = [22, 23].map(|seed| format!("\"{}\"", varied(seed, 40_000)));
    let values = column(&vec![Value::from(format!("[{a},{b}]")); 3]);
    for before_end in [0, 1] {
        let mut segment = build(&[json_text(&[])], &values, &[]);
        replay(&segment, &[0]).expect("the undamaged row replays");
        let Stored::Shared(region) = &mut segment.regions[0].stored else {
            panic!("the elements are shared");
        };
        let blob = region
            .blobs
            .iter_mut()
            .find(|blob| blob.len as usize == a.len())
            .expect("the first element is stored");
        let frame = blob.frame as usize;
        blob.offset = region.frames[frame].raw_len - before_end;
        assert!(region.frames[frame + 1].raw_len >= blob.len);
        assert!(matches!(replay(&segment, &[0]), Err(HistoryError::Corrupt)));
    }
}

/// A repeat within one row keeps both positions, and a different separator or ending keeps its
/// own bytes without storing the elements again, also when every hash collides.
///
/// # Panics
///
/// Panics when a repeat, separator or ending is lost, an element is stored twice or a prefix is
/// shared by arrays that do not start alike.
#[test]
fn repeats_and_separators_survive() {
    let [a, b] = [20, 21].map(|seed| format!("{{\"content\":\"{}\"}}", varied(seed, 30_000)));
    let texts = [
        format!("[{a},{b}]"),
        format!("[{a} ,\n {b}]"),
        format!("[{a},{a},{b}]"),
        format!("[{a},{b}\n]"),
    ];
    let values = column(&texts.map(Value::from));
    for hash_mask in [u64::MAX, 0] {
        let mut builder = builder(&[json_text(&[])]);
        builder.hash_mask = hash_mask;
        let segment = build_with(&builder, &values, &[], AMPLE).expect("the build is ample");
        assert_eq!(segment.shared_rows(), 4);
        assert_eq!((stored(&segment, &a), stored(&segment, &b)), (1, 1));
        // A, then B after each of two separators, AA and AAB. Only the ending of the last row
        // differs from the first, so both end at one node.
        let region = shared(&segment);
        assert_eq!(region.nodes.len(), 5);
        assert_eq!(region.terminals[0].node, region.terminals[3].node);
        assert_replays(&segment, &values);
    }
}

/// The smallest grant that holds `values`, below which the build must refuse.
///
/// # Panics
///
/// Panics when a build fails for any reason but its grant.
fn smallest_grant(builder: &HistoryBuilder, values: &ArrayRef) -> usize {
    let (mut refused, mut smallest) = (0, AMPLE);
    while smallest - refused > 1 {
        let middle = refused + (smallest - refused) / 2;
        match build_with(builder, values, &[], middle) {
            Ok(_) => smallest = middle,
            Err(HistoryError::Capacity { granted }) => {
                assert_eq!(granted, middle);
                refused = middle;
            }
            Err(error) => panic!("unexpected failure: {error}"),
        }
    }
    smallest
}

/// Every grant, from the smallest that holds the rows unshared to one that holds them in a
/// single shared region, keeps each row exactly once and gives the same regions again.
///
/// # Panics
///
/// Panics when a row or element is lost or repeated, or an expected outcome is never reached.
#[test]
fn every_grant_conserves_rows() {
    let values = growing(|list| json!({"messages": list, "note": "unrelated"}));
    let builder = builder(&[native(&["messages"])]);
    let regions = |granted| {
        build_with(&builder, &values, &[], granted).map(|segment| {
            assert_replays(&segment, &values);
            let mut next = 0;
            for region in &segment.regions {
                assert_eq!(region.first, next);
                next += region.rows;
                // Row n holds the first n elements, so more elements or nodes would be left from
                // a refused row.
                if let Stored::Shared(shared) = &region.stored {
                    assert_eq!(
                        (shared.element_ends.len(), shared.nodes.len()),
                        (next, next)
                    );
                    assert!(lengths(shared).into_iter().eq(region.first + 1..=next));
                }
            }
            assert_eq!(next, values.len());
            segment
                .regions
                .iter()
                .map(|region| (region.rows, matches!(region.stored, Stored::Shared(_))))
                .collect::<Vec<_>>()
        })
    };
    let smallest = smallest_grant(&builder, &values);
    let mut seen = Vec::new();
    for granted in (smallest..smallest + 400_000).step_by(4_000) {
        let found = regions(granted).expect("a larger grant still holds the rows");
        assert_eq!(regions(granted).expect("the grant is unchanged"), found);
        if !seen.contains(&found) {
            seen.push(found);
        }
    }
    // No room to share, rollover into several regions, and a close with no room to seal.
    assert_eq!(seen.first(), Some(&vec![(1, false); 4]));
    assert!(
        seen.iter()
            .any(|regions| regions.len() > 1 && regions.iter().any(|(_, shared)| *shared))
    );
    assert!(seen.contains(&vec![(4, false)]));
    assert_eq!(seen.last(), Some(&vec![(4, true)]));
}

/// When either of two arrays fits but not both, the one declared first is shared.
///
/// # Panics
///
/// Panics when declaration order does not decide, or no grant is contested.
#[test]
fn the_first_declared_binding_wins_a_tight_grant() {
    // Long elements that compress well, so room to intern them runs out before room to seal.
    let list = |seed| vec![json!({"content": varied(seed, 5_000).repeat(10)}); 3];
    let values = column(&[json!({"x": list(30), "y": list(31)})]);
    let shared_bindings = |bindings: &[HistoryBinding], granted| {
        let segment = build_with(&builder(bindings), &values, &[], granted).ok()?;
        assert_replays(&segment, &values);
        (segment.shared_rows() == 1).then(|| {
            let lengths = lengths(shared(&segment));
            lengths.iter().map(|len| *len > 0).collect::<Vec<_>>()
        })
    };
    let (x, y) = (native(&["x"]), native(&["y"]));
    let smallest = smallest_grant(&builder(&[x.clone(), y.clone()]), &values);
    let mut contested = 0;
    for granted in (smallest..smallest + 400_000).step_by(8_000) {
        let alone = [&x, &y].map(|one| shared_bindings(std::slice::from_ref(one), granted));
        let both = shared_bindings(&[x.clone(), y.clone()], granted);
        if alone.iter().any(Option::is_none) || both == Some(vec![true, true]) {
            continue;
        }
        contested += 1;
        assert_eq!(both, Some(vec![true, false]));
        assert_eq!(shared_bindings(&[y.clone(), x.clone()], granted), both);
    }
    assert!(contested > 0);
}

/// Charges cover everything alive until an operation's scratch is gone, then equal what is held,
/// and last until the last buffer of the last owner is gone.
///
/// # Panics
///
/// Panics when a charge is returned early, late or not at all.
#[test]
fn charges_follow_the_last_owner() {
    let watched = Watched::new(&CancellationToken::new());
    let pool: Arc<dyn MemoryPool> = Arc::<Watched>::clone(&watched);
    let cancel = CancellationToken::new();
    let values = growing(|list| json!({"messages": list}));
    let columns = [HistoryColumn {
        field_id: FIELD,
        values: &values,
    }];
    let builder = builder(&[native(&["messages"])]);
    let segment = builder
        .build(&columns, &[], grant(&pool, AMPLE / 2), &cancel)
        .expect("the build is ample");
    assert_eq!(pool.reserved(), segment.retained_bytes());
    let rows = segment
        .replay(&[1, 3], grant(&pool, AMPLE / 4), &cancel)
        .expect("the rows replay");
    assert!(watched.cancel.is_cancelled(), "the pool saw the release");
    assert!(!watched.early.load(Ordering::Relaxed));
    drop(segment);
    assert!(pool.reserved() >= only(&rows).get_array_memory_size());
    let kept = only(&rows).as_struct().column(1).slice(1, 1);
    let charged = pool.reserved();
    drop(rows);
    assert_eq!(pool.reserved(), charged);
    drop(kept);
    assert_eq!(pool.reserved(), 0);

    let segment = build(&[native(&["messages"])], &values, &[]);
    let refused = segment.replay(&[3], grant(&pool, DECOMPRESSOR_BYTES + 1_000), &cancel);
    assert!(matches!(refused, Err(HistoryError::Capacity { .. })));
    cancel.cancel();
    let cancelled = segment.replay(&[3], grant(&pool, AMPLE), &cancel);
    assert!(matches!(cancelled, Err(HistoryError::Cancelled)));
    let cancelled = builder.build(&columns, &[], grant(&pool, AMPLE), &cancel);
    assert!(matches!(cancelled, Err(HistoryError::Cancelled)));
    assert_eq!(pool.reserved(), 0);
}

/// A JSON scan checks for cancellation within every 64 KiB it consumes, also around escapes and
/// after other work on the same meter.
///
/// # Panics
///
/// Panics when a cancelled scan returns an element or two checks are further apart.
#[test]
fn cancellation_interrupts_a_json_scan() {
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    // The escapes are the fewest that take more bytes than one interval.
    for content in [varied(40, 200_000), "\\u0061".repeat(10_923)] {
        let text = format!("[\"{content}\"]");
        let mut scan = JsonArray::new(text.as_bytes());
        assert!(matches!(
            scan.next(&mut Meter::new(&cancelled)),
            Err(HistoryError::Cancelled)
        ));
    }

    // An escape next to the second check does not delay it. The shortest prefix of the text that
    // reaches a check shows where the check is.
    let live = CancellationToken::new();
    let text = format!("[\"{}\\u0061{}\"]", "a".repeat(131_063), "a".repeat(20));
    let reached = |count: usize| {
        let lengths: Vec<usize> = (0..=text.len()).collect();
        lengths.partition_point(|len| {
            let mut meter = Meter::new(&live);
            let step = JsonArray::new(&text.as_bytes()[..*len]).next(&mut meter);
            step.expect("nothing is cancelled");
            meter.checks < count
        })
    };
    assert!(reached(1) <= 65_536 + 1);
    assert!(reached(2) <= text.len());
    assert!(reached(2) - reached(1) <= 65_536);

    // A scan resumed after a full interval of other work checks before its next byte.
    let mut scan = JsonArray::new(b"[1,2]");
    scan.next(&mut Meter::new(&live)).expect("it is an array");
    let mut meter = Meter::new(&cancelled);
    meter.bytes(65_536).expect("one interval needs no check");
    assert!(matches!(
        scan.next(&mut meter),
        Err(HistoryError::Cancelled)
    ));
}

/// Cancellation is seen between the two passes over one frame, between the frames of one
/// replay, while skipping declarations that match nothing and after the last step of either
/// operation, not only at the start of one.
///
/// # Panics
///
/// Panics when cancelled work completes or keeps a charge.
#[test]
fn cancellation_interrupts_long_work() {
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let live = CancellationToken::new();

    // One full frame is cleared and then decompressed, which is two intervals of work.
    let mut meter = Meter::new(&live);
    let mut budget = Budget::new(AMPLE);
    let mut encoder = FrameEncoder::new().expect("Zstd starts");
    let mut writer = encoder.frames(&mut budget);
    writer
        .put(&vec![7; FRAME_BYTES], &mut meter)
        .expect("the budget is ample");
    let full = writer.finish(&mut meter).expect("the frame is closed");
    let mut decoder = FrameDecoder::new().expect("Zstd starts");
    let mut decoded = DecodedFrames::new(&full, &mut budget, &mut meter).expect("it fits");
    let wanted = decoded.want_range(0..1, &mut meter);
    wanted.expect("the frame exists");
    let stopped = decoded.load(&mut decoder, &mut budget, &mut Meter::new(&cancelled));
    assert!(matches!(stopped, Err(Stop::Fail(HistoryError::Cancelled))));

    let branches = Branches::new();
    let mut replayer = Replayer {
        decoder: FrameDecoder::new().expect("Zstd starts"),
        scratch: ReplayScratch::default(),
        budget: Budget::new(AMPLE),
        meter: Meter::new(&cancelled),
    };
    let mut out = [ColumnOut::new(1, &mut replayer.budget).expect("the budget is ample")];
    let stopped = shared(&branches.segment).replay(1, std::iter::once(3), &mut out, &mut replayer);
    assert!(matches!(stopped, Err(Stop::Fail(HistoryError::Cancelled))));

    // One absent row against more declared arrays than fit between two checks.
    let absent: ArrayRef = {
        let mut absent = VariantColumnBuilder::with_capacity(1);
        absent.append_null();
        absent.finish()
    };
    let bindings: Vec<HistoryBinding> = (0..9_000)
        .map(|index| native(&[&index.to_string()]))
        .collect();
    let input = RowInput {
        columns: &[Column::new(FIELD, &absent).expect("the column is Variant storage")],
        bindings: &bindings,
        binding_columns: &vec![0; bindings.len()],
    };
    let mut budget = Budget::new(AMPLE);
    let mut meter = Meter::new(&cancelled);
    let admitted = OpenRegion::new(0).admit(&input, &[None], &[], &mut budget, &mut meter);
    assert!(matches!(admitted, Err(Stop::Fail(HistoryError::Cancelled))));

    // One null value against as many shared arrays elsewhere in its row.
    let source = Source::new(Cell {
        metadata: EMPTY_VARIANT_METADATA_BYTES,
        value: &[0],
        field_id: FIELD,
        row: 0,
    })
    .expect("the dictionary is empty");
    let holes: Vec<Hole> = (0..9_000).map(|binding| Hole { at: 1, binding }).collect();
    let mut seen = Vec::new();
    let mut meter = Meter::new(&cancelled);
    let mut canonical = Canonical::new(source, &mut seen, &mut budget, &mut meter)
        .expect("an empty dictionary needs no work");
    let mut sink = Growing {
        out: &mut Vec::new(),
        budget: &mut budget,
    };
    let root = source.root().expect("the value is a null");
    let written = canonical.write(&root, Cuts::Holes(&holes), &mut sink, &mut meter);
    assert!(matches!(written, Err(Stop::Fail(HistoryError::Cancelled))));

    // The pool cancels when an operation returns its spare grant, which is its last step.
    let late = CancellationToken::new();
    let watched = Watched::new(&late);
    let pool: Arc<dyn MemoryPool> = watched;
    let columns = [HistoryColumn {
        field_id: FIELD,
        values: &branches.values,
    }];
    let built = builder(&[]).build(&columns, &[], grant(&pool, AMPLE), &late);
    assert!(matches!(built, Err(HistoryError::Cancelled)));
    let late = CancellationToken::new();
    let watched = Watched::new(&late);
    let replay_pool: Arc<dyn MemoryPool> = watched;
    let read = branches
        .segment
        .replay(&[0], grant(&replay_pool, AMPLE), &late);
    assert!(matches!(read, Err(HistoryError::Cancelled)));
    assert_eq!((pool.reserved(), replay_pool.reserved()), (0, 0));
}

/// Work on many small entries stops within one interval too: the arrays of a long selection, and
/// the supplied parts of one short element.
///
/// # Panics
///
/// Panics when either runs on after cancellation, keeps a charge, or a long selection is not
/// reopened exactly in arrays short enough to check between two cancellation checks.
#[test]
fn cancellation_interrupts_many_small_entries() {
    let rows: Vec<Value> = (0..9_000).map(|row| json!(row)).collect();
    let mut values = VariantColumnBuilder::with_capacity(rows.len());
    for (row, value) in rows.iter().enumerate() {
        // Nulls only in the last array, so every array needs its own validity.
        if row > 8_500 && row % 3 == 0 {
            values.append_null();
        } else {
            values.append(&EncodedVariant::from_json(value).expect("fixture is a Variant"));
        }
    }
    let values = values.finish();
    let all: Vec<usize> = (0..rows.len()).collect();
    let reopened = replay(&build(&[], &values, &[]), &all).expect("the rows replay");
    let arrays = reopened.columns().next().expect("one column");
    let mut next = 0;
    for array in arrays {
        let offsets = array.as_struct().column(1).as_binary::<i32>().offsets();
        assert!(offsets.len() <= 8_192);
        for row in 0..array.len() {
            assert_eq!(cell(array, row), cell(&values, next));
            next += 1;
        }
    }
    assert_eq!(next, rows.len());

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let pool = new_pool();
    let charge = Arc::new(grant(&pool, AMPLE));
    let mut budget = Budget::new(AMPLE);
    let mut out = ColumnOut::new(rows.len(), &mut budget).expect("the budget is ample");
    for _ in &rows {
        out.end_row(false).expect("the offsets fit");
    }
    let mut finished = Vec::new();
    let stopped = out.finish(&charge, &mut finished, &mut Meter::new(&cancelled));
    assert!(matches!(stopped, Err(HistoryError::Cancelled)));
    assert!(finished.len() < arrays.len());
    drop((finished, charge));
    assert_eq!(pool.reserved(), 0);

    // One JSON string whose every byte is a part, so its envelope is only zero lengths. The
    // budget holds that envelope but not its interned copy, the next step after it.
    let text = "x".repeat(9_000);
    let values = column(&[json!(format!("[\"{text}\"]"))]);
    let start = text_range(&values, 0, &text, 0).start;
    let parts: Vec<HistoryPart> = (start..start + text.len())
        .map(|at| HistoryPart {
            row: 0,
            binding: 0,
            range: at..at + 1,
            class: HistoryClass::RESTRICTED,
        })
        .collect();
    let view = Column::new(FIELD, &values).expect("the column is Variant storage");
    let source = Source::new(view.cell(0).expect("the row is present")).expect("it is valid");
    let input = RowInput {
        columns: &[view],
        bindings: &[json_text(&[])],
        binding_columns: &[0],
    };
    let live = CancellationToken::new();
    for (token, expected) in [(&live, true), (&cancelled, false)] {
        let mut region = OpenRegion::new(u64::MAX);
        let mut budget = Budget::new(25_400);
        let mut meter = Meter::new(token);
        let admitted = region.admit(&input, &[Some(source)], &parts, &mut budget, &mut meter);
        assert_eq!(admitted.is_ok(), expected);
    }
}

/// A long array is walked in a loop over charged scratch that stops when cancelled.
///
/// # Panics
///
/// Panics when the array changes, or the walk ignores its budget or cancellation. A recursive
/// walk overflows the stack of the test.
#[test]
fn long_arrays_are_walked_in_a_loop() {
    let mut list = vec![json!(1); 20_000];
    list.push(json!(varied(70, 400_000)));
    let values = column(&vec![Value::from(list); 2]);
    let segment = build(&[native(&[])], &values, &[]);
    let region = shared(&segment);
    assert_eq!((region.nodes.len(), segment.shared_rows()), (20_001, 2));
    assert_replays(&segment, &values);

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let live = CancellationToken::new();
    let last = region.terminals[0].node;
    // Room for the whole walk, so growing the scratch cannot be what sees the cancellation.
    let mut chain = Vec::with_capacity(20_001);
    let mut ample = Budget::new(AMPLE);
    let stopped = region.chain(last, &mut chain, &mut ample, &mut Meter::new(&cancelled));
    assert!(matches!(stopped, Err(Stop::Fail(HistoryError::Cancelled))));
    let mut none = Budget::new(0);
    let refused = region.chain(last, &mut Vec::new(), &mut none, &mut Meter::new(&live));
    assert!(matches!(refused, Err(Stop::Full)));
}

/// The canonical buffers of one column without null rows, in the order the control packs them.
fn canonical_stream(values: &ArrayRef) -> Vec<u8> {
    let mut stream = vec![0_u8; values.len().div_ceil(8)];
    for row in 0..values.len() {
        stream[row / 8] |= 1 << (row % 8);
    }
    for child in values.as_struct().columns() {
        let child = child.as_binary::<i32>();
        for offset in child.offsets().iter() {
            stream.extend(offset.to_le_bytes());
        }
        stream.extend_from_slice(child.value_data());
    }
    stream
}

/// Compressed bytes of [`canonical_stream`] at 64 KiB read granularity.
///
/// # Panics
///
/// Panics when Zstd fails.
fn ordinary_cost(values: &ArrayRef) -> usize {
    canonical_stream(values)
        .chunks(64 * 1024)
        .map(|chunk| {
            zstd::bulk::compress(chunk, 3)
                .expect("Zstd compresses")
                .len()
        })
        .sum()
}

/// Sixteen calls that each append one distinct message of about 4 KiB to the array that `wrap`
/// puts under `messages`.
///
/// # Panics
///
/// Panics when a call is not a valid Variant.
fn sixteen_calls(wrap: fn(Vec<Value>) -> Value) -> ArrayRef {
    let messages: Vec<Value> = (0..16)
        .map(|call| json!({"role": "user", "content": varied(100 + call, 4_096)}))
        .collect();
    let rows: Vec<Value> = (1..=16)
        .map(|end| {
            json!({
                "model": "gpt-5",
                "temperature": 0.2,
                "metadata": {"call": end, "agent": "ledger"},
                "messages": wrap(messages[..end].to_vec()),
            })
        })
        .collect();
    column(&rows)
}

/// Sixteen growing calls cost less shared than compressed as they are, as a native array and as
/// JSON text, with every retained byte accounted for and both compressed controls holding the
/// same rows.
///
/// # Panics
///
/// Panics when any form loses a row, a message is stored twice or sharing costs more.
#[test]
fn sixteen_growing_calls_cost_less_shared() {
    let native_calls = sixteen_calls(Value::from);
    let json_calls = sixteen_calls(|list| Value::from(list).to_string().into());
    // JSON text has three distinct gaps: before, between and after the elements. Its 120 gaps
    // between elements are stored on 15 nodes.
    for (binding, values, gaps, joined) in [
        (native(&["messages"]), native_calls, 0, 0),
        (json_text(&["messages"]), json_calls, 3, 15),
    ] {
        // `build` drops its builder, so afterwards only the segment can hold what it needs.
        let (input, alive) = tracked(&values);
        let segment = build(std::slice::from_ref(&binding), &input, &[]);
        drop(input);
        assert!(alive.upgrade().is_none(), "{:?}", binding.encoding);
        let region = shared(&segment);
        // The 136 uses of 16 rows take one node per call.
        assert!(lengths(region).into_iter().eq(1..=16));
        assert_eq!((region.nodes.len(), region.terminals.len()), (16, 16));
        let between = region
            .nodes
            .iter()
            .filter(|node| node.parent != u32::MAX && node.gap != u32::MAX);
        assert_eq!(between.count(), joined);
        for call in 0..16 {
            assert_eq!(stored(&segment, &varied(100 + call, 4_096)), 1);
        }
        // One element of one part and one message per call, and one residual per row.
        assert_eq!(
            (region.blobs.len(), region.pieces.len()),
            (16 + gaps, 2 * 16)
        );
        assert_eq!((region.element_ends.len(), region.cells.len()), (16, 16));
        assert_eq!(segment.retained_bytes(), retained(&segment));
        let ordinary = ordinary_cost(&values);
        assert!(segment.retained_bytes() < ordinary);
        assert_replays(&segment, &values);

        // The control is the same canonical bytes in 64 KiB frames, and those give the rows back.
        let stream = canonical_stream(&values);
        let control = build(&[], &values, &[]);
        let contents: Vec<Vec<u8>> = frames(&control)
            .into_iter()
            .map(|(_, content)| content)
            .collect();
        assert!(
            contents[..contents.len() - 1]
                .iter()
                .all(|content| content.len() == 64 * 1024)
        );
        // The whole-segment frame holds what the control really packed, which is every row.
        let whole = zstd::bulk::compress(&contents.concat(), 3).expect("Zstd compresses");
        let restored = zstd::bulk::decompress(&whole, stream.len()).expect("a Zstd frame");
        assert_eq!(restored, stream);
        assert_eq!(ordinary_bytes(&control), ordinary);
        assert_replays(&control, &values);

        let each: Vec<HistoryRows> = (0..16)
            .map(|row| replay(&segment, &[row]).expect("the row replays"))
            .collect();
        let each_visited: usize = each.iter().map(HistoryRows::references_visited).sum();
        let all: Vec<usize> = (0..16).collect();
        let all = replay(&segment, &all).expect("the rows replay");
        println!(
            "{:?}: ordinary {ordinary}, whole segment {}, shared {}, peak scratch {}; \
             each row: {} bytes, {} references; one batch: {} bytes, {} references",
            binding.encoding,
            whole.len(),
            segment.retained_bytes(),
            segment.peak_scratch_bytes(),
            each.iter().map(HistoryRows::decoded_bytes).sum::<usize>(),
            each_visited,
            all.decoded_bytes(),
            all.references_visited(),
        );
        // Every use follows a node, its element and the one part of that. JSON text adds the gap
        // before each use and the ending of each row. Finding the frames and rebuilding the rows
        // follow all of them once each, however the rows are selected.
        let text = if joined > 0 { 136 + 16 } else { 0 };
        let visited = 2 * (3 * 136 + text);
        assert_eq!((each_visited, all.references_visited()), (visited, visited));
    }
}

/// Compressed bytes of a segment that must be one unshared region.
///
/// # Panics
///
/// Panics when the segment has another shape.
fn ordinary_bytes(segment: &HistorySegment) -> usize {
    let [
        Region {
            stored: Stored::Ordinary(region),
            ..
        },
    ] = &*segment.regions
    else {
        panic!("expected one ordinary region");
    };
    region.frames.iter().map(|frame| frame.bytes.len()).sum()
}

/// Sharing needs a strict saving over everything it retains, and neither unique values nor a repeat smaller than its own
/// overhead has one.
///
/// # Panics
///
/// Panics when a tie or a loss is shared, or a saving of one byte is not.
#[test]
fn sharing_without_a_saving_is_declined() {
    // Each byte allocated for the access boundary, used or not, costs one retained byte, which places the decision
    // exactly at a tie and one byte below it.
    let values = sixteen_calls(Value::from);
    let ordinary = ordinary_cost(&values);
    let with_access = |len: usize| {
        let mut builder = builder(&[native(&["messages"])]);
        builder.scope = scope(String::with_capacity(len));
        build_with(&builder, &values, &[], AMPLE).expect("the build is ample")
    };
    let tie = ordinary - retained(&with_access(0));
    let saving = with_access(tie - 1);
    assert_eq!(
        (saving.shared_rows(), retained(&saving)),
        (16, ordinary - 1)
    );
    assert_eq!(with_access(tie).shared_rows(), 0);

    let rows = |repeat: Option<Value>| -> Vec<Value> {
        (0..4)
            .map(|row| {
                let mut list = vec![json!({"content": varied(50 + row, 4_000)})];
                list.extend(repeat.clone());
                json!({"messages": list})
            })
            .collect()
    };
    for repeat in [None, Some(json!("again"))] {
        let values = column(&rows(repeat));
        let segment = build(&[native(&["messages"])], &values, &[]);
        assert_eq!(segment.shared_rows(), 0);
        assert_eq!(ordinary_bytes(&segment), ordinary_cost(&values));
        assert_replays(&segment, &values);
    }
}

/// The fixed charges for Zstd contexts cover what the library really allocates.
///
/// # Panics
///
/// Panics when a context outgrows its charge.
#[test]
fn codec_contexts_stay_within_their_charges() {
    let cancel = CancellationToken::new();
    let mut meter = Meter::new(&cancel);
    let mut budget = Budget::new(AMPLE);
    let values = growing(|list| json!({"messages": list}));
    let segment = build(&[native(&["messages"])], &values, &[]);

    let mut encoder = FrameEncoder::new().expect("Zstd starts");
    let mut writer = encoder.frames(&mut budget);
    writer
        .put(varied(60, 300_000).as_bytes(), &mut meter)
        .expect("the budget is ample");
    writer.finish(&mut meter).expect("the budget is ample");
    assert!(encoder.context_bytes() <= COMPRESSOR_BYTES);

    let mut replayer = Replayer {
        decoder: FrameDecoder::new().expect("Zstd starts"),
        scratch: ReplayScratch::default(),
        budget,
        meter,
    };
    let mut out = [ColumnOut::new(1, &mut replayer.budget).expect("the budget is ample")];
    shared(&segment)
        .replay(1, std::iter::once(3), &mut out, &mut replayer)
        .expect("the row replays");
    assert!(replayer.decoder.context_bytes() <= DECOMPRESSOR_BYTES);
}
