//! Tests for `CASE` predicate evaluation and scratch accounting in the
//! composite key tile producer.

use vortex::dtype::PType;

use super::*;
use crate::aggregate_exec::key_layout::IntCmpOp;

/// Predicate `column = 1`.
fn is_one(proj_col: usize) -> CaseIntPred {
    CaseIntPred::ColCmpI64 {
        proj_col,
        op: IntCmpOp::Eq,
        rhs: 1,
    }
}

/// Encodes truth values as the bits and validity of an integer column that is
/// `1` where true.
fn truth_column(values: impl Iterator<Item = Option<bool>>) -> (Vec<u64>, Vec<bool>) {
    values
        .map(|v| (u64::from(v == Some(true)), v.is_some()))
        .unzip()
}

/// `AND`, `OR`, and `NOT` follow SQL three-valued logic for every pairing of
/// true, false, and `NULL` operands.
///
/// # Panics
///
/// Panics if any truth-table entry differs.
#[test]
fn case_predicates_follow_three_valued_logic() {
    const T: Option<bool> = Some(true);
    const F: Option<bool> = Some(false);
    const N: Option<bool> = None;
    let states = [T, F, N];
    let pairs: Vec<_> = states
        .iter()
        .flat_map(|&a| states.map(|b| (a, b)))
        .collect();
    let a = truth_column(pairs.iter().map(|p| p.0));
    let b = truth_column(pairs.iter().map(|p| p.1));
    let cols = [&a, &b].map(|c| TileCol::RunEnd {
        bits: &c.0,
        valid: &c.1,
        ptype: PType::I64,
    });
    let eval = |pred: &CaseIntPred| -> Vec<Option<bool>> {
        let rows = 0..pairs.len();
        rows.map(|r| eval_pred(pred, &cols, r).expect("integer columns"))
            .collect()
    };
    let and = CaseIntPred::And(Box::new(is_one(0)), Box::new(is_one(1)));
    assert_eq!(eval(&and), [T, F, N, F, F, F, N, F, N]);
    let or = CaseIntPred::Or(Box::new(is_one(0)), Box::new(is_one(1)));
    assert_eq!(eval(&or), [T, T, T, T, F, N, T, N, N]);
    let not = CaseIntPred::Not(Box::new(is_one(0)));
    assert_eq!(eval(&not), [F, F, F, T, T, T, N, N, N]);
}

/// Unsigned comparisons keep values above `i64::MAX` positive.
///
/// # Panics
///
/// Panics if the comparison is evaluated as signed.
#[test]
fn unsigned_predicate_compares_beyond_signed_range() {
    let bits = [u64::MAX, 1];
    let valid = [true, true];
    let cols = [TileCol::RunEnd {
        bits: &bits,
        valid: &valid,
        ptype: PType::U64,
    }];
    let pred = CaseIntPred::ColCmpU64 {
        proj_col: 0,
        op: IntCmpOp::Gt,
        rhs: 5,
    };
    assert_eq!(eval_pred(&pred, &cols, 0).expect("unsigned"), Some(true));
    assert_eq!(eval_pred(&pred, &cols, 1).expect("unsigned"), Some(false));
}

/// A predicate nested six operators deep follows SQL three-valued logic for
/// every combination of its three operands.
///
/// # Panics
///
/// Panics if a combination differs from the reference.
#[test]
fn nested_case_predicate_follows_three_valued_logic() {
    let states = [Some(false), None, Some(true)];
    let rows: Vec<[usize; 3]> = (0..27).map(|i| [i / 9, i / 3 % 3, i % 3]).collect();
    let values = [0, 1, 2].map(|col| truth_column(rows.iter().map(|row| states[row[col]])));
    let cols = [0, 1, 2].map(|col| TileCol::RunEnd {
        bits: &values[col].0,
        valid: &values[col].1,
        ptype: PType::I64,
    });
    let and = |a, b| CaseIntPred::And(Box::new(a), Box::new(b));
    let or = |a, b| CaseIntPred::Or(Box::new(a), Box::new(b));
    let not = |a| CaseIntPred::Not(Box::new(a));
    let inner = or(is_one(1), and(is_one(2), not(is_one(0))));
    let pred = or(
        is_one(0),
        and(not(is_one(1)), or(is_one(2), and(is_one(0), not(inner)))),
    );
    for (r, &[a, b, c]) in rows.iter().enumerate() {
        // Ordered FALSE < NULL < TRUE, AND is the minimum and OR the maximum.
        let inner = b.max(c.min(2 - a));
        let expected = a.max((2 - b).min(c.max(a.min(2 - inner))));
        let got = eval_pred(&pred, &cols, r).expect("integer columns");
        assert_eq!(got, states[expected], "row {r}");
    }
}
