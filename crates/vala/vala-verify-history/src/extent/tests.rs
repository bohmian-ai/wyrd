//! What growing histories take, measured from their stored frames, and where
//! they stop fitting.

use std::borrow::Cow;

use serde_json::json;
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::execution::InputDeclaration;
use wyrd_spec::verification::state::TerminalFailure;
use wyrd_spec::verification::{VerificationError, VerificationExecutionStatus};

use super::Extent;
use crate::chain::CandidateError;
use crate::chain::tests::{admission, captured, key};
use crate::{Admission, Candidate, Chain, FRAME_BYTES, Fact, HistoryError, HistoryReader};

/// The bytes of every frame's fixed fields.
const HEADER: usize = 152;

/// A turn whose JSON takes `length` bytes.
///
/// # Panics
/// Panics when no turn is that short.
fn sized(length: usize) -> Fact<'static> {
    let empty = Extent::encoded(&turn("")).expect("it encodes");
    let empty = usize::try_from(empty).expect("small");
    turn(&"x".repeat(length - empty))
}

/// How an execution failed because of `message`.
///
/// # Panics
/// Panics when the static time is invalid.
pub(crate) fn failed(message: &str) -> Fact<'static> {
    Fact::Failed(Cow::Owned(TerminalFailure {
        status: VerificationExecutionStatus::Errored,
        error: VerificationError {
            code: "EXECUTION_EXHAUSTED".to_owned(),
            message: message.to_owned(),
        },
        ended_at: "2026-01-01T00:00:00Z".parse().expect("a time"),
    }))
}

/// A turn holding `text`.
pub(crate) fn turn(text: &str) -> Fact<'static> {
    Fact::Turn {
        session: Cow::Borrowed("s"),
        turn: Cow::Owned(json!(text)),
    }
}

/// What the frames of `candidates` store.
fn stored(candidates: &[Candidate]) -> Extent {
    let frames = || candidates.iter().flat_map(Candidate::frames);
    let bytes = frames().map(|frame| (frame.bytes.len() + HEADER) as u64);
    let facts = candidates.iter().filter_map(|it| it.frames().next());
    Extent {
        bytes: bytes.sum(),
        facts: facts.map(|frame| u64::from(frame.header.facts)).sum(),
    }
}

/// [`admission`] holding `value` as its answer.
///
/// # Panics
/// Panics when the static slot is invalid.
fn holding(value: InputDeclaration) -> Admission {
    let mut input = admission();
    let slot = SlotName::new("answer").expect("a slot");
    input.inputs.insert(slot, value);
    input
}

/// The payload bytes that take a history from `before` to `total` in one more
/// revision.
///
/// # Panics
/// Panics when no payload does.
fn payload(before: Extent, total: u64) -> usize {
    let left = usize::try_from(total - before.bytes).expect("addressable");
    (1..=256)
        .map(|frames: usize| (frames, left - frames * HEADER))
        .find(|(frames, payload)| payload.div_ceil(FRAME_BYTES) == *frames)
        .expect("a payload of that size")
        .1
}

/// Why a complete read of `candidates` cannot be used, if it cannot.
///
/// # Panics
/// Panics when the reader lost the execution.
fn refusal(ledger: &ByteLedger, candidates: &[&Candidate]) -> Option<String> {
    let end = candidates.last().expect("a revision").pointer();
    let mut reader = HistoryReader::new(ledger, &[(key(), end)]).expect("room for its directory");
    for frame in candidates.iter().rev().flat_map(|it| it.frames()) {
        reader.push(frame);
    }
    let (_, read) = reader.finish().next().expect("one execution");
    match read {
        Ok(_) => None,
        Err(HistoryError::Corrupt { reason, .. }) => Some(reason),
        Err(other) => Some(other.to_string()),
    }
}

/// A megabyte admitted once stays one megabyte however many small updates
/// follow it: each adds its own bytes and at most one frame header, the last
/// as much as the first, and a final decision only its own. Committed as one
/// batch they are the same number of facts and exactly the headers smaller.
/// Every count is what the stored frames hold and what a read finds.
///
/// # Panics
/// Panics when an earlier value is stored again, an update costs more at a
/// greater depth, or batching changes the facts.
#[test]
fn a_history_grows_only_by_what_is_added() {
    let ledger = ByteLedger::new(u64::MAX);
    let input = holding(InputDeclaration::Json {
        value: json!("x".repeat(1 << 20)),
    });
    let update = turn("0123456789");
    let alone = Extent::of(&update).expect("it encodes");
    assert!(alone.bytes < 300, "a small update");
    for depth in [1, 10, 100] {
        let root = || Candidate::input(key(), &input, &ledger).expect("fits");
        let mut separate = vec![root()];
        for revision in 0..depth {
            let chain = separate[revision].chain();
            let next = chain.next(captured(&ledger, std::slice::from_ref(&update)));
            separate.push(next.expect("fits"));
        }
        let first = stored(&separate[..1]);
        let grown = separate[depth].chain().extent();
        assert_eq!(grown, stored(&separate), "{depth}");
        assert_eq!(grown, first.plus(alone.times(depth as u64)), "{depth}");

        let mut updates = Vec::new();
        updates.resize_with(depth, || turn("0123456789"));
        let input = root();
        let batch = input.chain().next(captured(&ledger, &updates));
        let coalesced = [input, batch.expect("fits")];
        let joined = coalesced[1].chain().extent();
        assert_eq!(joined, stored(&coalesced), "{depth}");
        assert_eq!(joined.facts, grown.facts, "{depth}");
        let headers = ((depth - 1) * HEADER) as u64;
        assert_eq!(joined.bytes, grown.bytes - headers, "{depth}");

        for candidates in [&separate[..], &coalesced[..]] {
            let end = candidates[candidates.len() - 1].chain();
            let mut reader = HistoryReader::new(&ledger, &[(key(), end.selected())])
                .expect("room for its directory");
            for frame in candidates.iter().rev().flat_map(Candidate::frames) {
                reader.push(frame);
            }
            let (_, read) = reader.finish().next().expect("one execution");
            assert_eq!(read.expect("it reads").chain, end, "{depth}");
        }
    }
}

/// A File of any size is admitted as its descriptor.
///
/// # Panics
/// Panics when the admission grows with the File.
#[test]
fn a_file_takes_only_its_descriptor() {
    let ledger = ByteLedger::new(u64::MAX);
    let [small, huge] = [1, 1 << 40].map(|size_bytes: u64| {
        let input = holding(InputDeclaration::File {
            sha256: Sha256Hex::digest(b"contents"),
            size_bytes,
            format: serde_json::from_value(json!("pdf")).expect("a format"),
            filename: Some("large.pdf".to_owned()),
        });
        let digits = size_bytes.to_string().len() as u64;
        let input = Candidate::input(key(), &input, &ledger).expect("fits");
        input.chain().extent().bytes - digits
    });
    assert_eq!(small, huge);
    assert!(huge < 1024, "{huge}");
}

/// One turn that takes a history from `before` to `total` bytes.
fn filling(before: Extent, total: u64) -> Vec<Fact<'static>> {
    vec![sized(payload(before, total) - 8)]
}

/// A turn and a failure larger than what is kept back for it, which take a
/// history from `before` to `total` bytes.
///
/// # Panics
/// Panics when the static failure does not encode.
fn ending(before: Extent, total: u64) -> Vec<Fact<'static>> {
    const LAST: usize = 70_000;
    let empty = Extent::encoded(&failed("")).expect("it encodes");
    let message = LAST - usize::try_from(empty).expect("small");
    vec![
        sized(payload(before, total) - 8 - LAST - 8),
        failed(&"x".repeat(message)),
    ]
}

/// `count` small turns, then a failure if the history `ends`.
fn many(count: u64, ends: bool) -> Vec<Fact<'static>> {
    let turns = (0..count).map(|_| turn(""));
    turns.chain(ends.then(|| failed(""))).collect()
}

/// A history of exactly the most ordinary bytes, or facts, is written and
/// read, and so is one of exactly the most in all that a terminal decision
/// ends.
///
/// # Panics
/// Panics when a history within its limits is refused.
#[test]
fn every_limit_is_reached() {
    let ledger = ByteLedger::new(u64::MAX);
    let input = Candidate::input(key(), &admission(), &ledger).expect("fits");
    let (chain, before) = (input.chain(), input.chain().extent());
    let (ordinary, limit) = (Extent::ORDINARY, Extent::LIMIT);
    for (facts, bytes, count) in [
        (filling(before, ordinary.bytes), Some(ordinary.bytes), 2),
        (ending(before, limit.bytes), Some(limit.bytes), 3),
        (many(ordinary.facts - 1, false), None, ordinary.facts),
        (many(limit.facts - 2, true), None, limit.facts),
    ] {
        let next = chain.next(captured(&ledger, &facts)).expect("fits");
        let extent = next.chain().extent();
        assert_eq!(extent.facts, count);
        assert!(
            bytes.is_none_or(|bytes| extent.bytes == bytes),
            "{extent:?}"
        );
        assert_eq!(refusal(&ledger, &[&input, &next]), None, "{extent:?}");
    }
}

/// One byte or one fact past a limit is not offered, and what precedes
/// a terminal decision must itself be within the ordinary limit.
///
/// # Panics
/// Panics when a revision within its limit is refused or one past it is
/// offered.
#[test]
fn nothing_past_a_limit_is_offered() {
    let ledger = ByteLedger::new(u64::MAX);
    let input = Candidate::input(key(), &admission(), &ledger).expect("fits");
    let after = |extent: Extent, facts: &[Fact<'_>]| {
        let chain = Chain {
            extent,
            ..input.chain()
        };
        chain.next(captured(&ledger, facts))
    };
    let work = sized(1_000);
    let end = failed(&"x".repeat(70_000));
    for (limit, fact) in [(Extent::ORDINARY, &work), (Extent::LIMIT, &end)] {
        let full = limit.less(Extent::of(fact).expect("it encodes"));
        let fact = std::slice::from_ref(fact);
        assert!(after(full, fact).is_ok());
        for over in [Extent { bytes: 1, facts: 0 }, Extent { bytes: 0, facts: 1 }] {
            let offered = after(full.plus(over), fact);
            assert!(matches!(offered, Err(CandidateError::TooLarge)));
        }
    }
    let early = after(Extent::ORDINARY, &[work, failed("")]);
    assert!(matches!(early, Err(CandidateError::TooLarge)));
}

/// Nothing follows a terminal decision: not in its batch, not as a later
/// revision offered by its writer or by one that read it back, however much
/// of the history is left, and not as one another writer stored anyway. An
/// empty revision is no exception.
///
/// # Panics
/// Panics when something does.
#[test]
fn a_decision_is_last() {
    let ledger = ByteLedger::new(u64::MAX);
    let input = Candidate::input(key(), &admission(), &ledger).expect("fits");
    let mut facts = captured(&ledger, &[failed("")]);
    assert!(!facts.capture_if(&turn(""), |_, _| true));
    let ended = input.chain().next(facts).expect("fits");
    let mut reader =
        HistoryReader::new(&ledger, &[(key(), ended.pointer())]).expect("room for its directory");
    for frame in [&ended, &input].into_iter().flat_map(Candidate::frames) {
        reader.push(frame);
    }
    let (_, read) = reader.finish().next().expect("one execution");
    let read = read.expect("it reads").chain;
    for later in [vec![], vec![turn("")], vec![failed("")]] {
        for chain in [ended.chain(), read] {
            let offered = chain.next(captured(&ledger, &later));
            assert!(matches!(offered, Err(CandidateError::Closed)), "{later:?}");
        }
        let unaware = Chain {
            closed: false,
            ..ended.chain()
        };
        let later = unaware.next(captured(&ledger, &later)).expect("fits");
        let refused = refusal(&ledger, &[&input, &ended, &later]);
        assert!(refused.is_some(), "a reader accepts it");
    }
}
