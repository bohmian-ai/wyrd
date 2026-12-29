//! Behavior of building and replaying shared histories.
//!
//! Expected frames, sharing and sizes are worked out here from the fixture text and plain Zstd,
//! never from what the builder reports about itself.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, AsArray, BinaryArray, StructArray};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use parquet_variant::{Variant, VariantBuilder};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_queue::variant::{EncodedVariant, VariantColumnBuilder};
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::vala::api::VARIANT_MAX_ENCODED_BYTES;
use wyrd_types::variant::variant_storage_fields;

use super::budget::{Budget, Meter, Stop};
use super::build::saves;
use super::frames::{COMPRESSOR_BYTES, DECOMPRESSOR_BYTES, FrameDecoder, FrameEncoder};
use super::json::JsonArray;
use super::region::SharedRegion;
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

fn new_pool() -> Arc<dyn MemoryPool> {
    Arc::new(GreedyMemoryPool::new(AMPLE))
}

fn grant(pool: &Arc<dyn MemoryPool>, bytes: usize) -> TrackedReservation {
    let mut grant = TrackedReservation::new("history", pool);
    grant.try_grow(bytes).expect("the pool holds the grant");
    grant
}

fn native(path: &[&str]) -> HistoryBinding {
    HistoryBinding {
        field_id: FIELD,
        path: path.iter().map(ToString::to_string).collect(),
        encoding: HistoryEncoding::Native,
    }
}

fn json_text(path: &[&str]) -> HistoryBinding {
    HistoryBinding {
        encoding: HistoryEncoding::JsonText,
        ..native(path)
    }
}

fn builder(bindings: &[HistoryBinding]) -> HistoryBuilder {
    let scope = HistoryScope {
        tenant: DataTenantId::SYSTEM_OWNER,
        table: TableRef::new(BifrostNamespace::Gateway, "calls"),
        output: Uuid::nil(),
        access: "deployment-1".to_owned(),
    };
    HistoryBuilder::new(scope, bindings.to_vec()).expect("bindings are distinct")
}

fn column(rows: &[Value]) -> ArrayRef {
    let mut column = VariantColumnBuilder::with_capacity(rows.len());
    for row in rows {
        column.append(&EncodedVariant::from_json(row).expect("fixture is a Variant"));
    }
    column.finish()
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

fn build(bindings: &[HistoryBinding], values: &ArrayRef, parts: &[HistoryPart]) -> HistorySegment {
    build_with(&builder(bindings), values, parts, AMPLE).expect("the build is ample")
}

fn replay(segment: &HistorySegment, rows: &[usize]) -> Result<HistoryRows, HistoryError> {
    segment.replay(rows, grant(&new_pool(), AMPLE), &CancellationToken::new())
}

/// The value of one row, or `None` for a null row.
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
fn assert_replays(segment: &HistorySegment, expected: &ArrayRef) {
    let all: Vec<usize> = (0..expected.len()).collect();
    let rows = replay(segment, &all).expect("every row replays");
    for row in all {
        assert_eq!(
            cell(&rows.columns()[0], row),
            cell(expected, row),
            "row {row}"
        );
        let alone = replay(segment, &[row]).expect("the row replays");
        assert_eq!(
            cell(&alone.columns()[0], 0),
            cell(expected, row),
            "row {row} alone"
        );
    }
}

/// Reproducible text that Zstd cannot reduce much and that no other `seed` repeats.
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

fn count(haystack: &[u8], needle: &str) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle.as_bytes())
        .count()
}

/// Times `text` occurs in everything the segment retains.
fn stored(segment: &HistorySegment, text: &str) -> usize {
    frames(segment)
        .iter()
        .map(|(_, content)| count(content, text))
        .sum()
}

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
        let expected = values.slice(0, values.len());
        let segment = build(std::slice::from_ref(&binding), &values, &[]);
        assert_eq!(segment.shared_rows(), 4, "{:?}", binding.path);
        assert_eq!(
            stored(&segment, &varied(0, 20_000)),
            1,
            "{:?}",
            binding.path
        );
        drop(values);
        assert_replays(&segment, &expected);

        let undeclared = build(&[native(&["elsewhere"])], &expected, &[]);
        assert_eq!(undeclared.shared_rows(), 0, "{:?}", binding.path);
        assert_replays(&undeclared, &expected);
    }
}

/// A gateway's scalar input is not parsed for a native binding, however much it looks like JSON.
#[test]
fn json_looking_text_stays_ordinary_under_a_native_binding() {
    let values = growing(|list| json!({"input": Value::from(list).to_string()}));
    let segment = build(&[native(&["input"])], &values, &[]);
    assert_eq!(segment.shared_rows(), 0);
    assert_replays(&segment, &values);
}

/// One column with two bindings keeps every kind of absence apart, restores JSON text byte for
/// byte and stores shared values once beside one residual per row.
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
        row(json!([{"out": step}]), json!("[{\"unfinished\": tru")),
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
    let segment = build(&[native(&["steps"]), json_text(&["k.v"])], &values, &[]);

    let region = shared(&segment);
    assert_eq!(stored(&segment, &step), 1);
    assert_eq!(stored(&segment, &message), 1);
    assert_eq!(stored(&segment, "unrelated"), 8);
    // Only the first two rows and the text of row seven and the steps of row five are shared.
    let lengths: Vec<u32> = region
        .use_ends
        .iter()
        .scan(0, |start, end| Some(end - std::mem::replace(start, *end)))
        .collect();
    assert_eq!(
        lengths,
        [2, 9, 3, 9, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 9, 0, 0, 0, 0]
    );
    assert_replays(&segment, &values);
    let reopened = replay(&segment, &[0]).expect("the row replays");
    let value = cell(&reopened.columns()[0], 0).expect("the row is present");
    let restored = value.get_object_field("k.v").expect("the text is present");
    assert_eq!(restored.as_string(), Some(text.as_str()));
}

/// A malformed value fails the build even when no binding looks at it.
#[test]
fn invalid_variant_fails_the_build() {
    let valid = EncodedVariant::from_json(&json!({"a": ["b"]})).expect("fixture is a Variant");
    let mut value = valid.value().to_vec();
    value.truncate(value.len() - 1);
    let values = raw_row(valid.metadata(), &value);
    let failed = build_with(&builder(&[]), &values, &[], AMPLE);
    assert!(matches!(
        failed,
        Err(HistoryError::InvalidVariant {
            field_id: FIELD,
            row: 0
        })
    ));
}

/// A value that replay could push past the format's size limit is not shared, and one already
/// past it is refused.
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
            cell(
                &replay(&segment, &[0]).expect("the row replays").columns()[0],
                0
            ),
            cell(&values, 0)
        );
    }
    let mut oversized = VariantBuilder::new();
    oversized.append_value(varied(9, limit).as_str());
    let (metadata, value) = oversized.finish();
    let failed = build_with(&builder(&[]), &raw_row(&metadata, &value), &[], AMPLE);
    assert!(matches!(failed, Err(HistoryError::InvalidVariant { .. })));
}

/// Where the long string `text` is encoded in `row`, header included, for its `nth` occurrence.
fn text_range(values: &ArrayRef, row: usize, text: &str, nth: usize) -> std::ops::Range<usize> {
    let value = values.as_struct().column(1).as_binary::<i32>().value(row);
    let at = value
        .windows(text.len())
        .enumerate()
        .filter(|(_, window)| *window == text.as_bytes())
        .nth(nth)
        .expect("the row holds the text")
        .0;
    at - 5..at + text.len()
}

fn part(values: &ArrayRef, row: usize, text: &str, class: HistoryClass) -> HistoryPart {
    HistoryPart {
        row,
        binding: 0,
        range: text_range(values, row, text, 0),
        class,
    }
}

/// A tool result supplied as a part is stored once across a retry under a new id and a user
/// envelope, in frames of its own, and every call keeps its identity and order.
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
    let whole = |row, class| {
        let text = text_range(&values, row, &text, 0);
        HistoryPart {
            row,
            binding: 0,
            range: text.start + 5..text.end,
            class,
        }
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
    assert_eq!(stored(&classes, &text[..3_000]), 4);
    assert_replays(&classes, &values);
}

/// Equal native values share under different dictionaries, and unequal names, types and
/// spellings stay apart when every hash collides.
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

/// Reading rows decodes exactly the frames their own values are in, once each.
#[test]
fn replay_decodes_only_the_selected_branches() {
    let branches = Branches::new();
    let [a, b, c, d] = branches.letters.each_ref().map(String::as_str);
    let region = shared(&branches.segment);
    assert_eq!(region.element_ends.len(), 4);
    assert_eq!(region.use_ends.as_ref(), [1, 3, 6, 9, 11, 13]);
    let with_b = (0..6)
        .filter(|row| {
            let rows = replay(&branches.segment, &[*row]).expect("the row replays");
            let values = rows.columns()[0].as_struct().column(1).clone();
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
}

/// A selection or stored reference that is out of range fails the whole read, and damage to one
/// branch leaves the others readable.
#[test]
fn damaged_branches_fail_without_partial_rows() {
    let damage = |apply: fn(&mut SharedRegion)| {
        let mut branches = Branches::new();
        let Stored::Shared(region) = &mut branches.segment.regions[0].stored else {
            panic!("the branches are shared");
        };
        apply(region);
        for rows in [&[2][..], &[1, 2]] {
            assert!(matches!(
                replay(&branches.segment, rows),
                Err(HistoryError::Corrupt)
            ));
        }
        replay(&branches.segment, &[1, 5]).expect("the undamaged rows replay");
    };
    // Row ABC ends at use six, whose element, part and frame belong to it alone.
    damage(|region| region.uses[5] = 40);
    damage(|region| region.pieces[5] = 40);
    damage(|region| region.blobs[2].len += 1);
    damage(|region| region.blobs[2].frame = 40);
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
}

/// A repeat within one row keeps both positions, and a different separator keeps its own bytes
/// without storing the elements again.
#[test]
fn repeats_and_separators_survive() {
    let [a, b] = [20, 21].map(|seed| format!("{{\"content\":\"{}\"}}", varied(seed, 30_000)));
    let texts = [
        format!("[{a},{b}]"),
        format!("[{a} ,\n {b}]"),
        format!("[{a},{a},{b}]"),
    ];
    let values = column(&texts.map(Value::from));
    let segment = build(&[json_text(&[])], &values, &[]);
    assert_eq!(segment.shared_rows(), 3);
    assert_eq!((stored(&segment, &a), stored(&segment, &b)), (1, 1));
    assert_replays(&segment, &values);
}

/// The smallest grant that holds `values`, below which the build must refuse.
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
                // Row n holds the first n elements, so more elements or uses would be left from
                // a refused row.
                if let Stored::Shared(shared) = &region.stored {
                    assert_eq!(shared.element_ends.len(), next);
                    let uses: usize = (region.first + 1..=next).sum();
                    assert_eq!(shared.uses.len(), uses);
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
#[test]
fn the_first_declared_binding_wins_a_tight_grant() {
    // Long elements that compress well, so room to intern them runs out before room to seal.
    let list = |seed| vec![json!({"content": varied(seed, 5_000).repeat(10)}); 3];
    let values = column(&[json!({"x": list(30), "y": list(31)})]);
    let shared_bindings = |bindings: &[HistoryBinding], granted| {
        let segment = build_with(&builder(bindings), &values, &[], granted).ok()?;
        assert_replays(&segment, &values);
        (segment.shared_rows() == 1).then(|| {
            let ends = &shared(&segment).use_ends;
            (0..bindings.len())
                .map(|at| ends[at] > at.checked_sub(1).map_or(0, |before| ends[before]))
                .collect::<Vec<_>>()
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

/// Charges equal what is held, and last until the last buffer of the last owner is gone.
#[test]
fn charges_follow_the_last_owner() {
    let pool = new_pool();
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
    drop(segment);
    let array_bytes = rows.columns()[0].get_buffer_memory_size();
    assert!(pool.reserved() >= array_bytes);
    let kept = rows.columns()[0].as_struct().column(1).slice(1, 1);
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

/// Cancellation is seen inside one long string and between the frames of one replay, not only
/// at the start of an operation.
#[test]
fn cancellation_interrupts_long_work() {
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let text = format!("[\"{}\"]", varied(40, 200_000));
    let mut scan = JsonArray::new(text.as_bytes());
    assert!(matches!(
        scan.next(&mut Meter::new(&cancelled)),
        Err(HistoryError::Cancelled)
    ));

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

/// Sixteen calls that each append one distinct message of about 4 KiB cost less shared than
/// compressed as they are, with every retained byte accounted for.
#[test]
fn sixteen_growing_calls_cost_less_shared() {
    let messages: Vec<Value> = (0..16)
        .map(|call| json!({"role": "user", "content": varied(100 + call, 4_096)}))
        .collect();
    let rows: Vec<Value> = (1..=16)
        .map(|end| {
            json!({
                "model": "gpt-5",
                "temperature": 0.2,
                "metadata": {"call": end, "agent": "ledger"},
                "messages": messages[..end],
            })
        })
        .collect();
    let values = column(&rows);
    let segment = build(&[native(&["messages"])], &values, &[]);
    let region = shared(&segment);
    assert_eq!(region.uses.len(), 136);
    assert_eq!(region.use_ends.len(), 16);
    for call in 0..16 {
        assert_eq!(stored(&segment, &varied(100 + call, 4_096)), 1);
    }

    let payload: usize = region.frames.iter().map(|frame| frame.bytes.len()).sum();
    // Frame headers, payload positions, two pieces per element, element ends, references,
    // reference ends and residual positions.
    let retained = "calls".len()
        + "deployment-1".len()
        + size_of::<Region>()
        + payload
        + 24 * region.frames.len()
        + 12 * 16
        + 4 * 2 * 16
        + 4 * 16
        + 4 * 136
        + 4 * 16
        + 12 * 16;
    assert_eq!(segment.retained_bytes(), retained);
    let ordinary = ordinary_cost(&values);
    assert!(segment.retained_bytes() < ordinary);
    assert_replays(&segment, &values);

    let each: Vec<HistoryRows> = (0..16)
        .map(|row| replay(&segment, &[row]).expect("the row replays"))
        .collect();
    let all: Vec<usize> = (0..16).collect();
    let all = replay(&segment, &all).expect("the rows replay");
    println!(
        "flat {} ordinary {ordinary} peak scratch {}; each row: {} bytes, {} references; \
         one batch: {} bytes, {} references",
        segment.retained_bytes(),
        segment.peak_scratch_bytes(),
        each.iter().map(HistoryRows::decoded_bytes).sum::<usize>(),
        each.iter()
            .map(HistoryRows::references_visited)
            .sum::<usize>(),
        all.decoded_bytes(),
        all.references_visited(),
    );
    // An element and its one part per use.
    assert_eq!(all.references_visited(), 2 * 136);
}

/// Sharing needs a strict saving, and neither unique values nor a repeat smaller than its own
/// overhead has one.
#[test]
fn sharing_without_a_saving_is_declined() {
    assert!(saves(99, 100));
    assert!(!saves(100, 100));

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
        let [
            Region {
                stored: Stored::Ordinary(region),
                ..
            },
        ] = &*segment.regions
        else {
            panic!("expected one ordinary region");
        };
        assert_eq!(region.compressed_bytes(), ordinary_cost(&values));
        assert_replays(&segment, &values);
    }
}

/// The fixed charges for Zstd contexts cover what the library really allocates.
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
