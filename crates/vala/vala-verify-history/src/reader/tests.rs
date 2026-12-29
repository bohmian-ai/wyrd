//! Selected histories read back out of storage that returns too much, too
//! little, or the wrong bytes.

use std::borrow::Cow;
use std::collections::BTreeSet;

use serde_json::json;
use uuid::Uuid;
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{Producer, RequirementOutcome};
use wyrd_spec::verification::state::{ExecutionState, InvocationRecord, TerminalSelection};

use super::{EndReader, HeldFrame, History, HistoryError, HistoryReader, TOO_LARGE};
use crate::chain::tests::{admission, began, captured, key, released, revisions, turn};
use crate::extent::tests::{failed, turn as small};
use crate::{
    Candidate, End, Extent, FRAME_BYTES, Fact, Frame, HISTORY_FORMAT, HistoryKey, Parent, Pointer,
    Won,
};

/// Every frame of `candidate`, owned.
fn frames(candidate: &Candidate) -> Vec<Frame<'static>> {
    candidate.frames().map(Frame::into_owned).collect()
}

/// The history of [`key`] ending at `selected`, out of a completed read of
/// `read`.
///
/// # Errors
/// Returns why it cannot be used.
///
/// # Panics
/// Panics when the reader lost the execution.
fn read(
    ledger: &ByteLedger,
    selected: Pointer,
    read: impl IntoIterator<Item = Frame<'static>>,
) -> Result<History, HistoryError> {
    let mut reader =
        HistoryReader::new(ledger, &[(key(), selected)]).expect("room for its directory");
    for frame in read {
        reader.push(frame);
    }
    reader.finish().next().expect("one execution").1
}

/// The state after each of the three [`revisions`], written out by hand.
///
/// # Panics
/// Panics when the static step is not a task ID.
fn states() -> [ExecutionState; 3] {
    let input = ExecutionState {
        identity: Some(admission().identity),
        ..ExecutionState::default()
    };
    let review = TaskId::new("review").expect("task id");
    let released = ExecutionState {
        sequence: 1,
        invocations: vec![InvocationRecord {
            sequence: 1,
            producer: Producer::plain(&review, 1),
            settlement: None,
            tool_calls_spent: 2,
            released: true,
        }],
        ..input.clone()
    };
    let turned = ExecutionState {
        agent_sessions: [(
            "s".to_owned(),
            vec![json!({ "z": 1, "a": "x".repeat(600_000) })],
        )]
        .into(),
        ..released.clone()
    };
    [input, released, turned]
}

/// From every depth, revision zero included, the reader reaches the exact
/// input and folds the exact state, out of frames in reverse order, each
/// stored twice, among siblings of every revision and another tenant's
/// frames. The next revision it would write is the one the writer offered.
///
/// # Panics
/// Panics when a depth is refused or reads differently.
#[test]
fn every_depth_reads_its_exact_state() {
    let ledger = ByteLedger::new(u64::MAX);
    let revisions = revisions(&ledger);
    let siblings: Vec<_> = revisions
        .iter()
        .map(|(_, chain)| chain.next(captured(&ledger, &[began(7)])).expect("fits"))
        .collect();
    for (depth, expected) in states().into_iter().enumerate() {
        let (selected, chain) = &revisions[depth];
        let mut stored = frames(&siblings[depth]);
        for revision in (0..=depth).rev() {
            let own = frames(&revisions[revision].0);
            stored.extend(own.iter().rev().cloned());
            stored.extend(own.iter().cloned().map(|mut frame| {
                frame.header.key.tenant = DataTenantId::new_v7();
                frame
            }));
            stored.extend(own);
            if let Some(below) = revision.checked_sub(1) {
                stored.extend(frames(&siblings[below]));
            }
        }
        let history = read(&ledger, selected.pointer(), stored).expect("the chain is complete");
        assert_eq!(history.chain, *chain, "{depth}");
        assert_eq!(history.admission, admission(), "{depth}");
        assert_eq!(history.state, expected, "{depth}");
        let next = |chain: &crate::Chain| {
            let facts = captured(&ledger, &[began(2)]);
            chain.next(facts).expect("fits").pointer()
        };
        assert_eq!(next(&history.chain), next(chain), "{depth}");
    }
    drop((revisions, siblings));
    assert_eq!(ledger.used(), 0, "every charge is returned");
}

/// Each defect of a completed read has its own error, whichever healthy
/// execution shares the read, and none of them folds an older prefix.
///
/// # Panics
/// Panics when a defect is accepted or misclassified, the healthy history is
/// refused, or a refused one keeps memory.
#[test]
fn a_defect_refuses_only_its_own_history() {
    let ledger = ByteLedger::new(u64::MAX);
    let revisions = revisions(&ledger);
    let selected = revisions[2].0.pointer();
    let [zero, one, two] = [0, 1, 2].map(|at: usize| frames(&revisions[at].0));
    let sibling = revisions[1].1.next(captured(&ledger, &[began(2)]));
    let sibling = frames(&sibling.expect("fits"));
    let changed = |frame: &Frame<'static>, change: &dyn Fn(&mut Frame<'static>)| {
        let mut frame = frame.clone();
        change(&mut frame);
        frame
    };
    let other_bytes = changed(&one[0], &|frame| frame.bytes.to_mut()[20] ^= 1);
    let other_parent = |input: bool| {
        changed(&one[0], &|frame| {
            let parent = frame.header.parent.as_mut().expect("a batch");
            let field = if input {
                &mut parent.input
            } else {
                &mut parent.predecessor
            };
            *field = Sha256Hex::digest(b"other");
        })
    };
    let newer = changed(&one[0], &|frame| frame.header.format = HISTORY_FORMAT + 1);
    let uncounted = changed(&one[0], &|frame| frame.header.facts = 1);
    let out_of_range = changed(&two[2], &|frame| frame.ordinal = 3);
    let moved = two[1].bytes[FRAME_BYTES - 1];
    let short = changed(&two[1], &|frame| {
        frame.bytes.to_mut().pop();
    });
    let long = changed(&two[2], &|frame| frame.bytes.to_mut().insert(0, moved));
    let foreign = changed(&one[0], &|frame| {
        frame.header.key.tenant = DataTenantId::new_v7();
    });
    let joined = |parts: &[&[Frame<'static>]]| parts.concat();
    let missing = |revision| HistoryError::Missing { revision };
    let corrupt = |revision| HistoryError::Corrupt {
        revision,
        reason: String::new(),
    };
    let unreadable = HistoryError::Incompatible {
        revision: 1,
        found: HISTORY_FORMAT + 1,
    };
    let cases = [
        ("nothing", vec![], missing(2)),
        ("only a prefix", joined(&[&one, &zero]), missing(2)),
        (
            "only a sibling",
            joined(&[&sibling, &one, &zero]),
            missing(2),
        ),
        (
            "no middle frame",
            joined(&[&two[..1], &two[2..], &one, &zero]),
            missing(2),
        ),
        ("no middle revision", joined(&[&two, &zero]), missing(1)),
        ("no input", joined(&[&two, &one]), missing(0)),
        (
            "another tenant's revision",
            joined(&[&two, &[foreign], &zero]),
            missing(1),
        ),
        (
            "a newer format",
            joined(&[&two, &[newer], &zero]),
            unreadable,
        ),
        (
            "other content",
            joined(&[&two, std::slice::from_ref(&other_bytes), &zero]),
            corrupt(1),
        ),
        (
            "a conflicting copy",
            joined(&[&two, &one, &[other_bytes], &zero]),
            corrupt(1),
        ),
        (
            "another predecessor",
            joined(&[&two, &[other_parent(false)], &zero]),
            corrupt(1),
        ),
        (
            "another input",
            joined(&[&two, &[other_parent(true)], &zero]),
            corrupt(1),
        ),
        (
            "another fact count",
            joined(&[&two, &[uncounted], &zero]),
            corrupt(1),
        ),
        (
            "the same content split elsewhere",
            joined(&[&two[..1], &[short, long], &one, &zero]),
            corrupt(2),
        ),
        (
            "an extra frame",
            joined(&[&[out_of_range], &two, &one, &zero]),
            corrupt(2),
        ),
    ];
    let peer = HistoryKey {
        tenant: DataTenantId::new_v7(),
        ..key()
    };
    let healthy = Candidate::input(peer, &admission(), &ledger).expect("fits");
    let held = ledger.used();
    for (case, stored, expected) in cases {
        let mut reader =
            HistoryReader::new(&ledger, &[(key(), selected), (peer, healthy.pointer())])
                .expect("room for its directory");
        for frame in stored.into_iter().chain(frames(&healthy)) {
            reader.push(frame);
        }
        let mut read = reader.finish();
        let (_, refused) = read.next().expect("the defective execution");
        let error = match refused.expect_err(case) {
            HistoryError::Corrupt { revision, .. } => corrupt(revision),
            error => error,
        };
        assert_eq!(error, expected, "{case}");
        let (_, recovered) = read.next().expect("the healthy execution");
        let recovered = recovered.expect(case);
        assert_eq!(recovered.chain.selected(), healthy.pointer(), "{case}");
        drop((recovered, read));
        assert_eq!(ledger.used(), held, "{case} keeps memory");
    }
}

/// A chain whose every digest matches is still refused when it does not end
/// in the input it names, names two inputs, or holds a fact that cannot
/// follow the ones before it.
///
/// # Panics
/// Panics when one of them is accepted.
#[test]
fn a_well_formed_chain_must_still_be_coherent() {
    let ledger = ByteLedger::new(u64::MAX);
    let (input, chain) = revisions(&ledger).swap_remove(0);
    let root = input.pointer().digest;
    let other = Sha256Hex::digest(b"other");
    let batch = |revision, predecessor, input, facts: &[Fact<'_>]| {
        let parent = Parent { predecessor, input };
        Candidate::new(
            key(),
            revision,
            Some(parent),
            captured(&ledger, facts),
            Extent::default(),
        )
        .expect("fits")
    };
    let misrooted = batch(1, root, other, &[began(1)]);
    let first = batch(1, root, root, &[began(1)]);
    let switched = batch(2, first.pointer().digest, other, &[released(1)]);
    let unstarted = chain.next(captured(&ledger, &[released(1)])).expect("fits");
    let skipped = chain.next(captured(&ledger, &[began(2)])).expect("fits");
    let reused = [began(1), released(1), released(1)];
    let reused = chain.next(captured(&ledger, &reused)).expect("fits");
    for (case, chain) in [
        ("another root", vec![&misrooted, &input]),
        ("two roots", vec![&switched, &first, &input]),
        ("an attempt that never began", vec![&unstarted, &input]),
        ("a skipped sequence", vec![&skipped, &input]),
        ("a released attempt changing", vec![&reused, &input]),
    ] {
        let stored: Vec<_> = chain
            .iter()
            .flat_map(|candidate| frames(candidate))
            .collect();
        let refused = read(&ledger, chain[0].pointer(), stored).expect_err(case);
        assert!(
            matches!(refused, HistoryError::Corrupt { .. }),
            "{case}: {refused}"
        );
    }
}

/// A history another writer stored is read up to exactly the ordinary limit,
/// or the whole one if a terminal decision ends it, and refused one byte or
/// one fact later. Nothing but that decision uses what is kept back for it,
/// even in a history it ends.
///
/// # Panics
/// Panics when a limit is off by one or its reserve holds anything else.
#[test]
fn nothing_past_a_limit_is_read() {
    let ledger = ByteLedger::new(u64::MAX);
    let (input, chain) = revisions(&ledger).swap_remove(0);
    let (work, end) = (small("work"), failed(&"x".repeat(70_000)));
    let open = [work.clone()];
    let ended = [work.clone(), end];
    let early = [work, failed("")];
    for (case, facts, counted, limit) in [
        ("ordinary", &open[..], &open[..], Extent::ORDINARY),
        ("ended", &ended, &ended, Extent::LIMIT),
        ("before its end", &early, &open, Extent::ORDINARY),
    ] {
        let next = chain.next(captured(&ledger, facts)).expect("fits");
        let taken = chain.next(captured(&ledger, counted)).expect("fits");
        // As if the history already held the rest of what the limit allows.
        let full = limit.less(taken.chain().extent());
        let read = |held| {
            let mut reader = HistoryReader::new(&ledger, &[(key(), next.pointer())])
                .expect("room for its directory");
            reader.chains[0].1.as_mut().expect("unread").extent = held;
            for frame in frames(&next).into_iter().chain(frames(&input)) {
                reader.push(frame);
            }
            reader.finish().next().expect("one execution").1
        };
        assert!(read(full).is_ok(), "{case}");
        for one in [Extent { bytes: 1, facts: 0 }, Extent { bytes: 0, facts: 1 }] {
            let refused = read(full.plus(one)).expect_err(case);
            assert!(
                matches!(&refused, HistoryError::Corrupt { reason, .. } if reason == TOO_LARGE),
                "{case}: {refused}"
            );
        }
    }
}

/// A history that does not fit now is refused under pressure and returns
/// what it charged, read again it fits, and neither losing siblings nor
/// repeated copies add to what an accepted one holds, whatever their volume:
/// more than a history's limit of them peaks where a few do.
///
/// # Panics
/// Panics when pressure is misclassified, memory is kept, or the unselected
/// frames are charged.
#[test]
fn only_selected_bytes_are_charged() {
    let offered = ByteLedger::new(u64::MAX);
    let revisions = revisions(&offered);
    let selected = revisions[2].0.pointer();
    let stored: Vec<_> = [2, 1, 0]
        .into_iter()
        .flat_map(|at: usize| frames(&revisions[at].0))
        .collect();
    let tight = ByteLedger::new(700_000);
    let refused = read(&tight, selected, stored.clone()).expect_err("it does not fit");
    assert!(matches!(refused, HistoryError::Pressure(_)), "{refused}");
    assert_eq!(tight.used(), 0, "a refused read returns its charge");

    let alone = ByteLedger::new(4_000_000);
    let history = read(&alone, selected, stored.clone()).expect("it fits");
    assert!(alone.used() >= 600_000, "the state's bytes stay charged");
    let crowded = |losers: i64, copies: usize| {
        let losers = (0..losers).flat_map(|spent| {
            let loser = [turn(), began(1 + spent)];
            let loser = revisions[1].1.next(captured(&offered, &loser));
            frames(&loser.expect("fits"))
        });
        let copies = (0..copies).flat_map(|_| stored[..3].to_vec());
        let crowd: Vec<_> = losers.chain(copies).chain(stored.clone()).collect();
        let bytes = crowd.iter().map(|frame| frame.bytes.len()).sum::<usize>();
        let ledger = ByteLedger::new(4_000_000);
        let same = read(&ledger, selected, crowd).expect("losers do not count");
        assert_eq!(same.state, history.state);
        assert_eq!(ledger.used(), alone.used());
        drop(same);
        assert_eq!(ledger.used(), 0);
        (bytes, ledger.peak())
    };
    let (few, peak) = crowded(1, 1);
    let (many, crowded_peak) = crowded(60, 5);
    assert!(few < 3_000_000 && many > 33_554_432, "{few} {many}");
    assert_eq!(crowded_peak, peak, "losers accumulate");
    // The one frame in hand while the selected ones are held.
    assert!(peak <= alone.peak() + FRAME_BYTES as u64);
    drop(history);
    assert_eq!(alone.used(), 0);
}

/// A buffer is charged at its allocation, not at the bytes it holds, from its
/// capture or its arrival until it is given back, and twice while it moves. A
/// refused fact takes none.
///
/// # Panics
/// Panics when spare capacity or a move is free, a refused fact is held, or a
/// charge outlives its buffer.
#[test]
fn spare_capacity_is_charged() {
    let ledger = ByteLedger::new(u64::MAX);
    let mut facts = captured(&ledger, &[turn()]);
    let held = ledger.used();
    let peak = ledger.peak();
    assert!((600_000..700_000).contains(&held), "{held}");
    assert!(!facts.capture_if(&turn(), |_, _| false));
    assert_eq!((ledger.used(), ledger.peak()), (held, peak), "it was kept");
    assert!(facts.capture_if(&turn(), |_, _| true));
    let moved = held + ledger.used();
    assert!(ledger.peak() >= moved, "a buffer moves uncharged");
    drop(facts);
    assert_eq!(ledger.used(), 0);

    let input = &revisions(&ledger)[0].0;
    let tight = ByteLedger::new(1 << 20);
    drop(read(&tight, input.pointer(), frames(input)).expect("exact buffers fit"));
    let mut spare = frames(input);
    spare[0].bytes.to_mut().reserve(1 << 20);
    let refused = read(&tight, input.pointer(), spare).expect_err("its buffer does not fit");
    assert!(matches!(refused, HistoryError::Pressure(_)), "{refused}");
    assert_eq!(tight.used(), 0);
}

/// A history whose encoding is small but whose integers decode into many
/// times its bytes is charged what they occupy: it is refused where only its
/// encoding fits, before anything is decoded, and holds at least its decoded
/// array while it is held.
///
/// # Panics
/// Panics when it is charged its encoding, or keeps memory.
#[test]
fn compact_values_are_charged_as_decoded() {
    const COUNT: usize = 200_000;
    let ledger = ByteLedger::new(u64::MAX);
    let (input, chain) = revisions(&ledger).swap_remove(0);
    let compact = Fact::Turn {
        session: Cow::Borrowed("s"),
        turn: Cow::Owned(vec![1; COUNT].into()),
    };
    let next = chain.next(captured(&ledger, &[compact])).expect("fits");
    let stored = || frames(&next).into_iter().chain(frames(&input));
    let encoded = next.chain().extent().bytes;
    assert!(encoded < 500_000, "{encoded}");
    let decoded = (COUNT * size_of::<serde_json::Value>()) as u64;

    let tight = ByteLedger::new(decoded);
    let refused = read(&tight, next.pointer(), stored()).expect_err("it does not fit");
    assert!(matches!(refused, HistoryError::Pressure(_)), "{refused}");
    assert_eq!(tight.used(), 0);
    let unread = tight.peak();
    assert!(unread < 3 * encoded, "{unread} was charged for a refusal");

    let ample = ByteLedger::new(6 * decoded);
    let history = read(&ample, next.pointer(), stored()).expect("it fits");
    assert!(ample.used() >= decoded, "{}", ample.used());
    assert_eq!(ample.used(), history.memory.bytes());
    drop(history);
    assert_eq!(ample.used(), 0);
}

/// The directory of a grouped read is charged by how many executions were
/// selected, before any frame arrives and until its last result is taken: one
/// byte less refuses the read, and refusal, cancellation in the middle of a
/// read and dropped results each return everything.
///
/// # Panics
/// Panics when a directory is free or refused where it fits, or a charge
/// outlives what it pays for.
#[test]
fn a_directory_is_charged_by_its_executions() {
    let offered = ByteLedger::new(u64::MAX);
    let input = Candidate::input(key(), &admission(), &offered).expect("fits");
    let group = |count: usize| {
        let peers = (1..count).map(|_| HistoryKey {
            tenant: DataTenantId::new_v7(),
            ..key()
        });
        let keys = [key()].into_iter().chain(peers);
        keys.map(|key| (key, input.pointer())).collect::<Vec<_>>()
    };
    let charged = |count| {
        let ledger = ByteLedger::new(u64::MAX);
        let _reader = HistoryReader::new(&ledger, &group(count)).expect("it fits");
        ledger.used()
    };
    let one = charged(1);
    assert!(one >= size_of::<(HistoryKey, Pointer)>() as u64, "{one}");
    for count in [10, 1_000] {
        let directory = charged(count);
        assert_eq!(directory, one * count as u64, "{count}");

        let exact = ByteLedger::new(directory);
        assert!(HistoryReader::new(&exact, &group(count)).is_ok(), "{count}");
        for short in [0, directory - 1] {
            let tight = ByteLedger::new(short);
            let refused = HistoryReader::new(&tight, &group(count)).err();
            assert!(
                matches!(refused, Some(HistoryError::Pressure(_))),
                "{count}: {refused:?}"
            );
            assert_eq!((tight.used(), tight.peak()), (0, 0), "{count}");
        }

        let ledger = ByteLedger::new(u64::MAX);
        let begun = || {
            let mut reader = HistoryReader::new(&ledger, &group(count)).expect("it fits");
            for frame in frames(&input) {
                reader.push(frame);
            }
            assert!(ledger.used() > directory, "{count}: the frames count too");
            reader
        };
        drop(begun());
        assert_eq!(ledger.used(), 0, "{count}: a cancelled read");
        let mut results = begun().finish();
        let (_, history) = results.next().expect("the execution read");
        let history = history.expect("it is complete");
        assert_eq!(results.by_ref().count(), count - 1);
        assert_eq!(ledger.used(), directory + history.memory.bytes());
        drop(results);
        assert_eq!(ledger.used(), history.memory.bytes(), "{count}");
        drop(history);
        assert_eq!(ledger.used(), 0, "{count}: dropped results");
    }
}

/// Every number and string a fact holds reads back exactly.
///
/// # Panics
/// Panics when one of them changes.
#[test]
fn values_read_back_exactly() {
    let ledger = ByteLedger::new(u64::MAX);
    let (input, chain) = revisions(&ledger).swap_remove(0);
    let value = json!({
        "b": [0.1, 1e-320, 1.797_693_134_862_315_7e308, 0.000_123_456_789_012_345_67],
        "a": [u64::MAX, i64::MIN, null, "\u{0}\u{1f600}\"\\"],
    });
    let fact = Fact::Turn {
        session: Cow::Borrowed("s"),
        turn: Cow::Borrowed(&value),
    };
    let next = chain.next(captured(&ledger, &[fact])).expect("fits");
    let stored = frames(&next).into_iter().chain(frames(&input));
    let state = read(&ledger, next.pointer(), stored)
        .expect("it reads")
        .state;
    assert_eq!(state.agent_sessions["s"][0].to_string(), value.to_string());
}

/// The end of each execution is read from its selected revision alone: the
/// exact outcome when that revision selects one, none otherwise, and the
/// input it names. The revisions before it, another candidate and another
/// admission's frames change nothing, and a revision that is missing, partial
/// or altered fails only its own execution.
///
/// # Panics
/// Panics when an end is read differently, a defect is accepted or spreads,
/// or memory is kept.
#[test]
fn an_end_is_read_from_its_selected_revision_alone() {
    let ledger = ByteLedger::new(u64::MAX);
    let input = admission();
    let selected: TerminalSelection = serde_json::from_value(json!({
        "result_id": "01890000-0000-7000-8000-00000000000d",
        "started_at": "2026-01-01T00:00:00Z",
        "ended_at": "2026-01-01T00:00:01Z",
        "outcome": { "verdict": "failed", "requirements": [], "steps": [], "evidence": {} },
    }))
    .expect("the static selection decodes");
    let won = Won {
        result_id: selected.result_id,
        verdict: selected.outcome.verdict,
        started_at: selected.started_at,
        ended_at: selected.ended_at,
    };
    let selection = Fact::Selected(Cow::Owned(selected));
    // As an execution that only awaits approvals records it.
    let waiting = || Fact::Waiting(Cow::Owned(BTreeSet::new()));
    let execution = |last: u128| HistoryKey {
        execution: ExecutionId::new(Uuid::from_u128(
            0x0189_0000_0000_7000_8000_0000_0000_0100 + last,
        ))
        .expect("an execution id"),
        ..key()
    };
    let history = |key: HistoryKey, facts: &[Fact<'_>]| {
        let zero = Candidate::input(key, &input, &ledger).expect("the input fits");
        let one = zero
            .chain()
            .next(captured(&ledger, &[began(1), released(1)]));
        let one = one.expect("a batch fits");
        let two = one.chain().next(captured(&ledger, facts)).expect("it fits");
        (zero, one, two)
    };
    let end = |zero: &Candidate, selected, parked| End {
        input: zero.pointer().digest,
        selected,
        parked,
    };

    let mut wanted = Vec::new();
    let mut stored = Vec::new();
    let mut expected = Vec::new();
    let cases = [
        ("won", vec![turn(), selection.clone()], Some(won), false),
        ("failed", vec![failed("stopped")], None, false),
        ("open", vec![turn()], None, false),
        ("parked", vec![turn(), waiting()], None, true),
        ("resumed", vec![waiting(), turn()], None, false),
    ];
    for (at, (case, facts, selected, parked)) in (0..).zip(&cases) {
        let key = execution(at);
        let (zero, one, two) = history(key, facts);
        let sibling = one.chain().next(captured(&ledger, &[began(2)]));
        for candidate in [&two, &sibling.expect("it fits"), &one, &two] {
            stored.extend(frames(candidate).into_iter().rev());
        }
        stored.extend(frames(&two).into_iter().map(|mut frame| {
            frame.header.key.admission_at += chrono::TimeDelta::seconds(1);
            frame
        }));
        wanted.push((key, two.pointer()));
        expected.push((key.execution, *case, Some(end(&zero, *selected, *parked))));
    }
    for (at, case) in (10..).zip(["missing", "partial", "altered"]) {
        let key = execution(at);
        let (_, one, two) = history(key, &[turn(), selection.clone()]);
        let mut own = frames(&two);
        match case {
            "missing" => own = frames(&one),
            "partial" => drop(own.pop()),
            _ => own[0].bytes.to_mut()[20] ^= 1,
        }
        stored.extend(own);
        wanted.push((key, two.pointer()));
        expected.push((key.execution, case, None));
    }

    let mut reader = EndReader::new(&ledger, &wanted).expect("room for its directory");
    for frame in stored {
        let charge = ledger.try_charge(frame.bytes.len() as u64).expect("room");
        reader.take(HeldFrame::new(frame, charge));
    }
    let super::Ends {
        mut read,
        _memory: memory,
    } = reader.finish();
    assert_eq!(
        ledger.used(),
        memory.bytes(),
        "no payload outlives its revision"
    );
    assert_eq!(read.len(), expected.len());
    for (execution, case, end) in expected {
        let read = read.remove(&execution).expect("one answer each");
        match (case, end) {
            (_, Some(end)) => assert_eq!(read.expect(case), end, "{case}"),
            ("altered", None) => assert!(
                matches!(read, Err(HistoryError::Corrupt { revision: 2, .. })),
                "{case}: {read:?}"
            ),
            (_, None) => assert!(
                matches!(read, Err(HistoryError::Missing { revision: 2 })),
                "{case}: {read:?}"
            ),
        }
    }
}

/// A winning revision read for its judgments keeps the first outcome of each
/// requirement and nothing beside them, charged until it is dropped. One that
/// does not end in an outcome is refused, and one there is no room to decode
/// is refused as pressure; neither keeps memory.
///
/// # Panics
/// Panics when a judgment is lost or replaced, or memory is kept or uncharged.
#[test]
fn a_judged_outcome_is_charged_for_what_it_keeps() {
    let requirement = |id: &str, outcome: &str| {
        json!({
            "id": id, "statement": "x".repeat(4096), "outcome": outcome, "reason": "",
            "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1},
        })
    };
    let selected: TerminalSelection = serde_json::from_value(json!({
        "result_id": "01890000-0000-7000-8000-00000000000d",
        "started_at": "2026-01-01T00:00:00Z",
        "ended_at": "2026-01-01T00:00:01Z",
        "outcome": { "verdict": "failed", "steps": [], "evidence": {}, "requirements": [
            requirement("each", "failed"), requirement("each", "passed"),
            requirement("other", "not_applicable"),
        ]},
    }))
    .expect("the static selection decodes");
    let result = selected.result_id;
    let open = ByteLedger::new(u64::MAX);
    let zero = Candidate::input(key(), &admission(), &open).expect("the input fits");
    let after = |facts: &[Fact<'_>]| {
        let next = zero.chain().next(captured(&open, facts));
        next.expect("a batch fits")
    };
    let won = after(&[turn(), Fact::Selected(Cow::Owned(selected))]);
    let judged = |ledger: &ByteLedger, revision: &Candidate| {
        let selected = [(key(), revision.pointer())];
        let mut reader = EndReader::judged(ledger, &selected)?;
        for frame in frames(revision) {
            let charge = ledger.try_charge(frame.bytes.len() as u64).expect("room");
            reader.take(HeldFrame::new(frame, charge));
        }
        let mut ends = reader.finish();
        ends.drain().next().expect("one answer").1
    };

    let ledger = ByteLedger::new(u64::MAX);
    let read = judged(&ledger, &won).expect("it is an outcome");
    assert_eq!(read.result_id, result);
    let outcomes: Vec<_> = read
        .outcomes
        .iter()
        .map(|(id, o)| (id.as_str(), *o))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("each", RequirementOutcome::Failed),
            ("other", RequirementOutcome::NotApplicable)
        ]
    );
    assert_eq!(ledger.used(), read.memory.bytes());
    assert!(
        (1..4096).contains(&ledger.used()),
        "only the outcomes are kept"
    );
    assert!(ledger.peak() > 3 * 4096, "the decoded fact was charged");
    drop(read);
    assert_eq!(ledger.used(), 0);

    let unfinished = judged(&ledger, &after(&[turn()]));
    assert!(
        matches!(unfinished, Err(HistoryError::Corrupt { revision: 1, .. })),
        "{unfinished:?}"
    );
    let stored: usize = frames(&won).iter().map(|frame| frame.bytes.len()).sum();
    let directory = EndReader::judged(&ledger, &[(key(), won.pointer())]).map(|_| ledger.used());
    let directory = directory.expect("room for its directory");
    let small = ByteLedger::new(directory + stored as u64 + 1024);
    let refused = judged(&small, &won);
    assert!(
        matches!(refused, Err(HistoryError::Pressure(_))),
        "{refused:?}"
    );
    assert_eq!(
        (ledger.used(), small.used()),
        (0, 0),
        "a refusal keeps memory"
    );
}

/// The directory of many selected revisions is charged before it is made and
/// until its answers are dropped. Without room for all of it nothing is made
/// or kept, whichever way the revisions are to be read.
///
/// # Panics
/// Panics when a directory is uncharged, made without room, or kept.
#[test]
fn the_directory_of_many_ends_is_charged_while_it_is_held() {
    let input = Candidate::input(key(), &admission(), &ByteLedger::new(u64::MAX));
    let pointer = input.expect("the input fits").pointer();
    let selected: Vec<_> = (0..50)
        .map(|_| {
            let execution = ExecutionId::new_v7();
            (HistoryKey { execution, ..key() }, pointer)
        })
        .collect();

    let ledger = ByteLedger::new(u64::MAX);
    let reader = EndReader::judged(&ledger, &selected).expect("room");
    let needed = ledger.used();
    let chains = selected.len() * size_of::<super::ChainReader>();
    assert!(needed > chains as u64, "{needed} bytes for {chains}");
    let ends = reader.finish();
    assert_eq!(ends.read.len(), selected.len());
    let answers = selected.len() * size_of::<(ExecutionId, Result<crate::Judged, HistoryError>)>();
    assert!(ledger.used() > answers as u64, "the answers stay charged");
    drop(ends);
    assert_eq!(ledger.used(), 0);

    let tight = ByteLedger::new(needed - 1);
    let refused = EndReader::judged(&tight, &selected).err();
    assert!(
        matches!(refused, Some(HistoryError::Pressure(_))),
        "{refused:?}"
    );
    let tight = ByteLedger::new(chains as u64);
    let refused = EndReader::new(&tight, &selected).err();
    assert!(
        matches!(refused, Some(HistoryError::Pressure(_))),
        "{refused:?}"
    );
    assert_eq!(tight.used(), 0, "a refusal keeps memory");
}
