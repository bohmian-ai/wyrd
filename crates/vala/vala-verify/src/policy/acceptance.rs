//! Checked CEL programs and the decisions they produce on borrowed JSON.

use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::{Value, json};
use wyrd_spec::card::verifier::PolicyLanguage;
use wyrd_spec::verification::execution::RequirementOutcome::{self, Failed, Inconclusive, Passed};

use super::{
    DEFAULT_MAX_COMPREHENSION_ITERATIONS, DEFAULT_MAX_EVAL_STEPS, PolicyArtifactPayload,
    PolicyCompileError, compile_policy, eval,
};

/// Compile once and run the emitted payload against each independent expected outcome.
///
/// # Panics
/// Panics on rejection, interruption or a different judgment.
fn check(schema: &Value, source: &str, cases: &[(Value, RequirementOutcome)]) {
    let program = compile_policy(PolicyLanguage::Cel, "x", source, schema)
        .unwrap_or_else(|error| panic!("{source}: {error}"));
    let PolicyArtifactPayload::Cel(ir) = &program.payload;
    for (input, expected) in cases {
        let result = eval::evaluate_cel_ir(
            ir,
            input,
            DEFAULT_MAX_COMPREHENSION_ITERATIONS,
            DEFAULT_MAX_EVAL_STEPS,
            None,
        )
        .expect("uninterrupted evaluation");
        assert_eq!(
            &result.outcome, expected,
            "{source} on {input}: {}",
            result.reason
        );
    }
}

/// Optional presence and nullable values require distinct proofs before selection.
#[test]
fn guarded_reads() {
    let schema = json!({
        "$defs": {"Item": {"type":"object", "properties":{"price":{"type":"integer"}},
                           "required":["price"]}},
        "type":"object", "properties":{"item":{
            "anyOf":[{"$ref":"#/$defs/Item"},{"type":"null"}], "default":null}}
    });
    check(
        &schema,
        "!has(x.item) || x.item == null || x.item.price > 0",
        &[
            (json!({}), Passed),
            (json!({"item":null}), Passed),
            (json!({"item":{"price":1}}), Passed),
            (json!({"item":{"price":0}}), Failed),
        ],
    );
    for source in [
        "x.item == null || x.item.price > 0",
        "has(x.item) && x.item.price > 0",
    ] {
        assert!(
            matches!(
                compile_policy(PolicyLanguage::Cel, "x", source, &schema),
                Err(PolicyCompileError::UnguardedOptionalField { .. }
                    | PolicyCompileError::TypeError { .. })
            ),
            "{source}"
        );
    }
}

/// A dynamic key can reach every named field, even when all values are strings.
#[test]
fn dynamic_keys() {
    let mut schema = json!({"type":"object","required":["key"],
        "properties":{"key":{"type":"string"},"note":{"type":"string"}},
        "additionalProperties":{"type":"string"}});
    for source in ["x.note == 'ok'", "x['note'] == 'ok'", "x[x.key] == 'ok'"] {
        assert!(
            matches!(
                compile_policy(PolicyLanguage::Cel, "x", source, &schema),
                Err(PolicyCompileError::UnguardedOptionalField { .. }
                    | PolicyCompileError::TypeError { .. })
            ),
            "{source}"
        );
    }
    check(
        &schema,
        "has(x.note) && x[x.key] == 'ok'",
        &[
            (json!({"key":"note"}), Failed),
            (json!({"key":"note","note":"ok"}), Passed),
        ],
    );
    schema["required"] = json!(["key", "note"]);
    check(
        &schema,
        "x[x.key] == 'ok'",
        &[
            (json!({"key":"extra","note":"no","extra":"ok"}), Passed),
            (json!({"key":"note","note":"no","extra":"ok"}), Failed),
            (json!({"key":"missing","note":"ok"}), Inconclusive),
        ],
    );
}

// Count actual descents into local definitions after reference cache lookup.
thread_local! {
    static EXPANSIONS: RefCell<BTreeMap<String, usize>> = const { RefCell::new(BTreeMap::new()) };
}

/// Called immediately before recursively lowering a resolved local reference target.
pub(super) fn expanding_reference(reference: &str) {
    EXPANSIONS.with_borrow_mut(|counts| *counts.entry(reference.to_owned()).or_default() += 1);
}

/// Each level points twice to the same child. Every distinct target must contribute once.
#[test]
fn repeated_references() {
    for depth in [1, 6] {
        let mut schema =
            json!({"$defs":{"L0":{"type":"integer"}},"$ref":format!("#/$defs/L{depth}")});
        let mut input = json!(7);
        for level in 1..=depth {
            let child = json!({"$ref":format!("#/$defs/L{}",level-1)});
            schema["$defs"][format!("L{level}")] = json!({
                "type":"object","required":["a","b"],"properties":{"a":child,"b":child}
            });
            input = json!({"a":input,"b":input});
        }
        let source = format!(
            "x{} == 7 && x{} == 7",
            ".a".repeat(depth),
            ".b".repeat(depth)
        );
        EXPANSIONS.with_borrow_mut(BTreeMap::clear);
        check(&schema, &source, &[(input, Passed)]);
        let expected: BTreeMap<_, _> = (0..=depth).map(|n| (format!("#/$defs/L{n}"), 1)).collect();
        assert_eq!(EXPANSIONS.take(), expected);
    }
}

/// UTF-8 bytes count even in whitespace-padded source. The root has depth zero.
#[test]
fn source_and_depth_limits() {
    let schema = json!({"type":"integer"});
    let mut source = "'é' == 'é'".to_owned();
    source.push_str(&" ".repeat(65_536 - source.len()));
    check(&schema, &source, &[(json!(0), Passed)]);
    source.push(' ');
    assert!(matches!(
        compile_policy(PolicyLanguage::Cel, "x", &source, &schema),
        Err(PolicyCompileError::SourceTooLarge {
            bytes: 65_537,
            max_bytes: 65_536
        })
    ));
    // One comparison above a left-associated chain of additions.
    check(
        &schema,
        &format!("x{} == 63", " + 1".repeat(63)),
        &[(json!(0), Passed)],
    );
    assert!(matches!(
        compile_policy(
            PolicyLanguage::Cel,
            "x",
            &format!("x{} == 64", " + 1".repeat(64)),
            &schema
        ),
        Err(PolicyCompileError::NestingTooDeep { max_depth: 64 })
    ));
}

/// The first two cases come from cel-expr/cel-conformance at 979ab7aeacf446a72e2efa722e93de74e54628d2,
/// tests/simple/testdata/macros.textproto, exists/list_elem_some_true and all/list_elem_some_true.
#[test]
fn operators_and_macros() {
    let schema = json!({"type":"array","items":{"type":"integer"}});
    for (source, expected) in [
        ("[1, 2, 3].exists(e, e == 2)", Passed),
        ("[1, 2, 3].all(e, e == 2)", Failed),
        ("x.all(n, x.exists(m, m + n == 4))", Passed),
        ("x.all(n, x.exists(m, m + n == 5))", Failed),
        ("x.filter(n, n % 2 != 0).map(n, n * 2) == [2, 6]", Passed),
        ("size(x) == 3 && x[1] in [2, 4] && -x[0] <= -1", Passed),
        (
            "('a' + 'bc').startsWith('ab') && 'abc'.contains('b') && 'abc'.endsWith('c')",
            Passed,
        ),
        ("x.size() > 0 ? x[0] == 1 : x[9] == 1", Passed),
        ("true || x[9] == 1", Passed),
        ("false && x[9] == 1", Failed),
        ("x[9] == 1 || true", Passed),
        ("x[9] == 1 && false", Failed),
        ("x[9] == 1", Inconclusive),
        ("(x[1] - 2) * 3 >= 0", Passed),
    ] {
        check(&schema, source, &[(json!([1, 2, 3]), expected)]);
    }
    for source in [
        "size(1) == 1",
        "x.startsWith('a')",
        "x[true] == 1",
        "x.all(n, n + 1)",
        "x[0] + 'a' == 'a'",
    ] {
        assert!(
            matches!(
                compile_policy(PolicyLanguage::Cel, "x", source, &schema),
                Err(PolicyCompileError::TypeError { .. })
            ),
            "{source}"
        );
    }
}

/// Compare map contents across both runtime representations and operand orders.
#[test]
fn map_equality() {
    let schema = json!({"type":"object","additionalProperties":{"type":"integer"}});
    for source in ["x == {'a':1,'b':2}", "{'b':2,'a':1} == x"] {
        check(
            &schema,
            source,
            &[
                (json!({"b":2,"a":1}), Passed),
                (json!({"b":1,"a":2}), Failed),
                (json!({"b":2,"a":1,"c":3}), Failed),
            ],
        );
    }
    check(&schema, "{'a':1} == {'a':1}", &[(json!({}), Passed)]);
    check(&schema, "{'a':1} == {'b':1}", &[(json!({}), Failed)]);
    let pair = json!({"type":"array","items":schema});
    check(
        &pair,
        "x[0] == x[1]",
        &[
            (json!([{"a":1},{"a":1}]), Passed),
            (json!([{"a":1},{"a":2}]), Failed),
        ],
    );
}

/// Number division uses the checked type. Mixed comparisons preserve exact signed integers.
#[test]
fn checked_numbers() {
    check(
        &json!({"type":"number"}),
        "x / 2 == 1.5",
        &[(json!(3), Passed), (json!(3.0), Passed), (json!(4), Failed)],
    );
    let integer = json!({"type":"integer"});
    check(&integer, "x / 2 == 1", &[(json!(3), Passed)]);
    let exact = 1_i64 << 53;
    check(
        &integer,
        "x == 9007199254740992.0",
        &[(json!(exact), Passed), (json!(exact + 1), Failed)],
    );
    check(
        &integer,
        "9007199254740992.0 < x",
        &[
            (json!(exact - 1), Failed),
            (json!(exact), Failed),
            (json!(exact + 1), Passed),
        ],
    );
    check(
        &integer,
        "x < 9223372036854775808.0",
        &[(json!(i64::MAX), Passed)],
    );
    check(
        &integer,
        "x == -9223372036854775808.0",
        &[(json!(i64::MIN), Passed), (json!(i64::MIN + 1), Failed)],
    );
}
