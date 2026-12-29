//! One execution's account at, below and past its limits, and rebuilt from
//! what it recorded.

use std::borrow::Cow;
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::json;
use vala_verify_eval::{EffectBound, Growth};
use vala_verify_history::{Admission, Candidate, Extent, Fact, HistoryKey, HistoryReader};
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::{ExecutionId, SlotName};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{InputDeclaration, InvocationSettlement, Producer};
use wyrd_spec::verification::state::{ExecutionState, TerminalFailure};
use wyrd_spec::verification::{VerificationError, VerificationExecutionStatus};

use super::{HistoryAccount, Need, Reserved, owed};
use crate::progress::tests::Admitted;
use crate::state::tests::succeeded;

/// The first attempt of `step`.
///
/// # Panics
/// Panics when `step` is not a task ID.
fn attempt(step: &str) -> Producer {
    Producer::plain(&TaskId::new(step).expect("task id"), 1)
}

/// `producer` starting as entry `sequence`.
fn began(sequence: i64, producer: &Producer) -> Fact<'_> {
    Fact::Began {
        sequence,
        producer: Cow::Borrowed(producer),
    }
}

/// Entry `sequence` ending with `settlement`.
fn settled(sequence: i64, settlement: &InvocationSettlement) -> Fact<'_> {
    Fact::Settled {
        sequence,
        settlement: Cow::Borrowed(settlement),
    }
}

/// `text` recorded in the session `session`.
fn turn<'a>(session: &'a str, text: &str) -> Fact<'a> {
    Fact::Turn {
        session: Cow::Borrowed(session),
        turn: Cow::Owned(json!(text)),
    }
}

/// An execution that ended with a message of `length` bytes.
fn failed(length: usize) -> Fact<'static> {
    Fact::Failed(Cow::Owned(TerminalFailure {
        status: VerificationExecutionStatus::Errored,
        error: VerificationError {
            code: "code".to_owned(),
            message: "x".repeat(length),
        },
        ended_at: Utc::now(),
    }))
}

/// An account of an execution that recorded `recorded` and settled nothing.
fn account(recorded: Extent) -> HistoryAccount {
    let ledger = ByteLedger::new(u64::MAX);
    HistoryAccount::new(&ledger, recorded, &ExecutionState::default())
}

/// The most the first attempt of `step` records within `bound`.
///
/// # Panics
/// Panics when the static settlement does not encode.
fn effect(step: &str, bound: Option<EffectBound>) -> Need {
    Need::of(&Growth::Effect {
        producer: &attempt(step),
        settlement: succeeded(step, 1),
        bound,
    })
    .expect("it encodes")
}

/// One byte and one fact.
const ONE: [Extent; 2] = [Extent { bytes: 1, facts: 0 }, Extent { bytes: 0, facts: 1 }];

/// A fact that ends exactly at the ordinary limit is recorded and one a
/// single byte or fact past it is not, nor is anything after it, however
/// small; the failure still is. A terminal decision may fill the whole limit
/// and not exceed it by a byte.
///
/// # Panics
/// Panics when either limit is off by one, the reserve is given to ordinary
/// work, or a full execution cannot record its failure.
#[test]
fn ordinary_work_stops_where_the_reserve_begins() {
    let fact = turn("s", "small");
    let takes = Extent::of(&fact).expect("it encodes");
    let full = Extent::ORDINARY.less(takes);
    for full in [
        Extent { facts: 0, ..full },
        Extent { bytes: 0, ..full },
        full,
    ] {
        let mut exact = account(full);
        assert!(exact.capture(&fact), "{full:?}");
        assert!(!exact.exhausted());
        assert!(exact.close(&failed(8 * 1024)), "{full:?}: no way to end");
    }
    for one in ONE {
        let mut over = account(full.plus(one));
        assert!(!over.capture(&fact), "{one:?} over");
        assert!(over.exhausted());
        assert_eq!(over.facts.extent(), Extent::default(), "nothing is kept");
        assert!(!over.capture(&turn("s", "")), "work went on");
        let need = Need::of(&Growth::Attempt(&attempt("a"))).expect("it encodes");
        assert_eq!(over.reserve(&need, None), Reserved::Never);
        assert!(over.close(&failed(8 * 1024)), "{one:?}: no way to end");
    }

    let decision = failed(100_000);
    let takes = Extent::of(&decision).expect("it encodes");
    assert!(account(Extent::LIMIT.less(takes)).close(&decision));
    for one in ONE {
        let mut over = account(Extent::LIMIT.less(takes).plus(one));
        assert!(!over.close(&decision), "{one:?} over");
        assert!(over.close(&failed(0)) == (one.facts == 0), "{one:?}");
    }
}

/// Two attempts that fit alone and not together, by bytes or by facts alone,
/// never hold room at once. The second gets it once the first settled with
/// less than it might have, and only then. One without a maximum, or that
/// could never fit, gets none and ends the execution.
///
/// # Panics
/// Panics when both hold room, the first's unused room is not given back, or
/// an unbounded attempt gets any.
#[test]
fn attempts_never_hold_more_than_fits_together() {
    let bytes = EffectBound::returning(Extent::LIMIT.bytes / 3);
    let facts = EffectBound {
        records: 30_000,
        ..EffectBound::returning(0)
    };
    for bound in [bytes, facts] {
        let mut account = account(Extent::default());
        let Reserved::Room(first) = account.reserve(&effect("a", Some(bound)), None) else {
            panic!("the first fits: {bound:?}");
        };
        let second = effect("b", Some(bound));
        assert_eq!(account.reserve(&second, None), Reserved::Later);
        let (producer, result) = (attempt("a"), succeeded("a", 1));
        assert!(account.capture(&began(1, &producer)));
        assert!(account.capture(&settled(1, &result)));
        drop(account.freeze());
        assert_eq!(
            account.reserve(&second, None),
            Reserved::Later,
            "still held"
        );
        account.release(first);
        assert!(matches!(account.reserve(&second, None), Reserved::Room(_)));
        assert!(!account.exhausted());
    }
    let too_many = EffectBound {
        tool_calls: 50_000,
        ..EffectBound::returning(0)
    };
    for bound in [
        None,
        Some(EffectBound::returning(Extent::LIMIT.bytes)),
        Some(too_many),
    ] {
        let mut account = account(Extent::default());
        assert_eq!(account.reserve(&effect("a", bound), None), Reserved::Never);
        assert!(account.exhausted(), "{bound:?}");
    }
}

/// An attempt with most of a history free still records nothing beyond the
/// maximum it was admitted with: not one more turn, nor a longer one, nor a
/// longer settlement. The execution then goes on to nothing but its failure,
/// and another attempt's room was never touched.
///
/// # Panics
/// Panics when an excess is recorded, or an exact fit is not.
#[test]
fn nothing_is_recorded_past_an_attempts_maximum() {
    let own = "claim:step:a:-:-";
    let encoded = |fact: &Fact<'_>| Extent::encoded(fact).expect("it encodes");
    let asked = turn(own, "asked");
    let bound = EffectBound {
        records: 1,
        record_bytes: encoded(&asked),
        ..EffectBound::returning(0)
    };
    let (producer, result) = (attempt("a"), succeeded("a", 1));
    let mut longer = result.clone();
    let InvocationSettlement::Action { result: step, .. } = &mut longer else {
        panic!("an action");
    };
    step.output = Some(json!("x".repeat(1000)));
    let started = || {
        let mut account = account(Extent::default());
        let large = EffectBound::returning(1 << 20);
        for need in [effect("a", Some(bound)), effect("b", Some(large))] {
            assert!(matches!(account.reserve(&need, None), Reserved::Room(_)));
        }
        assert!(account.capture(&began(1, &producer)));
        assert!(account.admits_turn(own));
        account
    };
    let mut exact = started();
    assert!(exact.capture(&asked) && exact.capture(&settled(1, &result)));

    let mut spent = started();
    assert!(spent.capture(&asked));
    assert!(!spent.admits_turn(own), "a turn past the last");
    assert!(spent.exhausted());
    for excess in [
        vec![turn(own, "asked?")],
        vec![asked.clone(), asked],
        vec![settled(1, &longer)],
    ] {
        let mut account = started();
        let (last, fitting) = excess.split_last().expect("an excess");
        assert!(fitting.iter().all(|fact| account.capture(fact)));
        let beside = account.rooms[1].left;
        assert!(!account.capture(last), "{last:?}");
        assert!(account.exhausted());
        assert_eq!(account.rooms[1].left, beside);
        assert!(account.close(&failed(0)), "no way to end");
    }
}

/// Evidence only the outcome holds is owed from the moment it may be added.
/// Of two attempts running at once each may add exactly what it was given,
/// and not a byte of what the other still holds, in whichever order they
/// return. What an attempt that never reported may have added stays owed.
///
/// # Panics
/// Panics when evidence is free, an allowance is given twice, shared or
/// refused, or an excess is accepted.
#[test]
fn evidence_only_the_outcome_holds_is_owed() {
    let read = |slot: &str, length: usize| {
        let value = json!("x".repeat(length));
        let slot = SlotName::new(slot).expect("slot");
        BTreeMap::from([(slot, InputDeclaration::Json { value })])
    };
    let size = |evidence: &BTreeMap<_, _>| Extent::encoded(evidence).expect("it encodes");
    let attached = read("file", 100);
    let mut full = account(Extent::ORDINARY.less(owed(size(&attached) - 1)));
    assert!(!full.evidence(None, &attached), "it cannot fit");

    let (large, small) = (read("more", 500), read("less", 5));
    let started = |allowances: [u64; 2]| {
        let mut account = account(Extent::default());
        assert!(account.evidence(None, &attached));
        assert_eq!(account.used(), owed(size(&attached)));
        let rooms = ["a", "b"].into_iter().zip(1..).zip(allowances);
        let rooms = rooms.map(|((step, sequence), evidence_bytes)| {
            let bound = EffectBound {
                evidence_bytes,
                ..EffectBound::returning(0)
            };
            let room = account.reserve(&effect(step, Some(bound)), None);
            assert!(account.capture(&began(sequence, &attempt(step))));
            let Reserved::Room(room) = room else {
                panic!("it fits");
            };
            room
        });
        let rooms: Vec<_> = rooms.collect();
        (account, rooms)
    };
    let (a, b) = (attempt("a"), attempt("b"));
    let all = size(&attached) + size(&large) + size(&small);
    for order in [[(&a, &large), (&b, &small)], [(&b, &small), (&a, &large)]] {
        let (mut account, _) = started([size(&large), size(&small)]);
        let promised = account.used().plus(account.promised());
        for (producer, evidence) in order {
            assert!(account.evidence(Some(producer), evidence), "{producer:?}");
        }
        assert_eq!(account.evidence, all);
        assert_eq!(account.used().plus(account.promised()), promised);
        assert!(!account.evidence(Some(&b), &small), "given twice");
        assert!(account.exhausted());
    }
    for tight in [0, size(&small) - 1] {
        let (mut account, _) = started([size(&large), tight]);
        assert!(
            !account.evidence(Some(&b), &small),
            "from another's: {tight}"
        );
        assert!(account.exhausted());
        assert_eq!(account.rooms[0].evidence, size(&large));
    }

    let (mut account, rooms) = started([size(&large), size(&small)]);
    for room in rooms {
        account.release(room);
    }
    assert_eq!(account.evidence, all, "it may have been added");
}

/// What an attempt records comes out of its own room until it is spent:
/// nothing is counted beside the room as well, and a decision or another
/// attempt's facts leave it whole.
///
/// # Panics
/// Panics when an attempt's fact is counted twice or taken from another's
/// room.
#[test]
fn an_attempt_spends_its_own_room() {
    let bound = EffectBound {
        tool_calls: 1,
        records: 2,
        record_bytes: 1024,
        ..EffectBound::returning(1024)
    };
    let mut account = account(Extent::default());
    for step in ["a", "b"] {
        let reserved = account.reserve(&effect(step, Some(bound)), None);
        assert!(matches!(reserved, Reserved::Room(_)));
    }
    let promised = |account: &HistoryAccount| account.used().plus(account.promised());
    let whole = promised(&account);
    let (producer, result) = (attempt("a"), succeeded("a", 1));
    let spent = Fact::Spent {
        sequence: 1,
        tool_calls: 1,
        released: false,
    };
    let session = |step: &str| format!("claim:step:{step}:-:-");
    let (own, other) = (session("a"), session("c"));
    for fact in [
        began(1, &producer),
        turn(&own, "asked"),
        spent,
        settled(1, &result),
    ] {
        assert!(account.capture(&fact));
        assert_eq!(promised(&account), whole, "it is counted beside its room");
    }
    let stranger = turn(&other, "asked");
    let before = account.used();
    assert!(account.capture(&stranger));
    let added = account.used().less(before);
    assert!(added.facts == 1 && added.bytes > 0);
    assert_eq!(promised(&account), whole.plus(added), "from another's room");
}

/// An account rebuilt from the selected history and its state counts exactly
/// what the one that recorded them did, in however many batches: each byte
/// and fact once, and what the outcome repeats of a settlement once more.
///
/// # Panics
/// Panics when a restart loses or repeats a charge.
#[test]
fn a_restart_rebuilds_the_same_account() {
    let ledger = ByteLedger::new(u64::MAX);
    let key = HistoryKey {
        tenant: DataTenantId::new_v7(),
        execution: ExecutionId::new_v7(),
        admission_at: DateTime::UNIX_EPOCH,
    };
    let input = Admission {
        identity: Admitted::new().identity,
        inputs: BTreeMap::new(),
        routes: BTreeMap::new(),
        source: None,
    };
    let mut revisions = vec![Candidate::input(key, &input, &ledger).expect("fits")];
    let mut chain = revisions[0].chain();
    let mut live = HistoryAccount::new(&ledger, chain.extent(), &ExecutionState::default());
    let (a, b) = (attempt("a"), attempt("b"));
    let (large, small) = ("x".repeat(600_000), succeeded("b", 1));
    let result = succeeded("a", 1);
    for batch in [
        vec![began(1, &a), turn("s", &large)],
        vec![settled(1, &result)],
        vec![began(2, &b), settled(2, &small), turn("s", "done")],
    ] {
        for fact in &batch {
            assert!(live.capture(fact));
        }
        let pending = live.used();
        let next = chain.next(live.freeze()).expect("fits");
        chain = next.chain();
        revisions.push(next);
        assert_eq!(live.used(), pending, "freezing changes no charge");
        assert_eq!(live.recorded, chain.extent());

        let mut reader = HistoryReader::new(&ledger, &[(key, chain.selected())])
            .expect("room for its directory");
        for frame in revisions.iter().rev().flat_map(Candidate::frames) {
            reader.push(frame);
        }
        let (_, history) = reader.finish().next().expect("one execution");
        let history = history.expect("it reads");
        let rebuilt = HistoryAccount::new(&ledger, history.chain.extent(), &history.state);
        assert_eq!(rebuilt.used(), live.used());
    }
    assert!(live.settled > 0);
}

/// Room the process has no memory for is refused without ending the
/// execution, and given once there is memory.
///
/// # Panics
/// Panics when pressure exhausts the execution or is not noticed.
#[test]
fn pressure_is_not_exhaustion() {
    let ledger = ByteLedger::new(1 << 20);
    let mut account = HistoryAccount::new(&ledger, Extent::default(), &ExecutionState::default());
    let need = effect("a", Some(EffectBound::returning(300_000)));
    let elsewhere = ledger.try_charge(1 << 19).expect("free");
    assert_eq!(account.reserve(&need, None), Reserved::Pressure);
    assert!(!account.exhausted());
    drop(elsewhere);
    assert!(matches!(account.reserve(&need, None), Reserved::Room(_)));
}
