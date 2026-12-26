//! What growing histories take, measured from their stored frames, and where
//! they stop fitting.

use std::borrow::Cow;

use serde_json::json;
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::execution::InputDeclaration;

use super::Extent;
use crate::chain::CandidateError;
use crate::chain::tests::{admission, captured, key};
use crate::{Admission, Candidate, Chain, FRAME_BYTES, Fact, HistoryError, HistoryReader};

/// The bytes of every frame's fixed fields.
const HEADER: usize = 152;

/// A turn holding `text`.
fn turn(text: &str) -> Fact<'static> {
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

/// The history that follows `chain` by one turn and then takes `total`
/// bytes.
///
/// # Errors
/// Returns why it cannot be offered.
///
/// # Panics
/// Panics when no turn has the remaining size.
fn reaching(
    ledger: &ByteLedger,
    chain: Chain,
    before: Extent,
    total: u64,
) -> Result<Candidate, CandidateError> {
    let left = usize::try_from(total - before.bytes).expect("addressable");
    let payload = (1..=256)
        .map(|frames: usize| (frames, left - frames * HEADER))
        .find(|(frames, payload)| payload.div_ceil(FRAME_BYTES) == *frames)
        .expect("a payload of that size")
        .1;
    let empty = usize::try_from(Extent::encoded(&turn("")).expect("it encodes")).expect("small");
    let text = "x".repeat(payload - 8 - empty);
    chain.next(captured(ledger, &[turn(&text)]))
}

/// Why a complete read of `candidates` cannot be used, if it cannot.
///
/// # Panics
/// Panics when the reader lost the execution.
fn refusal(ledger: &ByteLedger, candidates: &[&Candidate]) -> Option<String> {
    let end = candidates.last().expect("a revision").pointer();
    let mut reader = HistoryReader::new(ledger, [(key(), end)]);
    for frame in candidates.iter().rev().flat_map(|it| it.frames()) {
        reader.push(frame);
    }
    let (_, read) = reader.finish().pop().expect("one execution");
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
            let mut reader = HistoryReader::new(&ledger, [(key(), end.selected())]);
            for frame in candidates.iter().rev().flat_map(Candidate::frames) {
                reader.push(frame);
            }
            let (_, read) = reader.finish().pop().expect("one execution");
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

/// A history of exactly the most bytes, or the most facts, is written and
/// read; one byte or one fact more is neither offered nor, had another writer
/// stored it, read. Either limit alone decides.
///
/// # Panics
/// Panics when a history within both limits is refused or one past either is
/// accepted.
#[test]
fn both_limits_are_exact() {
    let ledger = ByteLedger::new(u64::MAX);
    let input = Candidate::input(key(), &admission(), &ledger).expect("fits");
    let chain = input.chain();
    let unlimited = Chain {
        extent: Extent::default(),
        ..chain
    };
    let (limit, before) = (Extent::LIMIT, chain.extent);
    let turns = |count: u64| {
        let mut turns = Vec::new();
        turns.resize_with(usize::try_from(count).expect("addressable"), || turn(""));
        captured(&ledger, &turns)
    };

    let full = reaching(&ledger, chain, before, limit.bytes).expect("fits");
    assert_eq!(full.chain().extent().bytes, limit.bytes);
    assert!(full.chain().extent().facts < limit.facts);
    assert_eq!(refusal(&ledger, &[&input, &full]), None);
    let many = chain.next(turns(limit.facts - 1)).expect("fits");
    assert_eq!(many.chain().extent().facts, limit.facts);
    assert!(many.chain().extent().bytes < limit.bytes);
    assert_eq!(refusal(&ledger, &[&input, &many]), None);

    let over = |chain| {
        let long = reaching(&ledger, chain, before, limit.bytes + 1);
        [long, chain.next(turns(limit.facts))]
    };
    for offered in over(chain) {
        assert!(matches!(offered, Err(CandidateError::TooLarge)));
    }
    for stored in over(unlimited) {
        let stored = stored.expect("another writer stores it");
        let refused = refusal(&ledger, &[&input, &stored]).expect("it is over");
        assert_eq!(refused, "its chain exceeds a history's limits");
    }
}
