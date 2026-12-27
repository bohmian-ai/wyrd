//! Revision identities against vectors computed outside this crate.

use std::borrow::Cow;

use chrono::DateTime;
use serde_json::json;
use uuid::Uuid;
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::Producer;

use super::{Candidate, Chain, Extent, FRAME_BYTES, HistoryKey, Parent};
use crate::{Admission, Fact, Facts};

/// Revision zero's one fact, spelled out as it is stored.
const INPUT: &str = concat!(
    r#"{"identity":{"verifier":{"kind":"Verifier","name":"direct","version":"1.0.0","#,
    r#""uid":"01890000-0000-7000-8000-00000000000c"},"subject":{"kind":"Service","#,
    r#""name":"direct","version":"1.0.0","uid":"01890000-0000-7000-8000-00000000000c"}},"#,
    r#""inputs":{"answer":{"kind":"json","value":{"z":1,"a":0.1}}}}"#
);

/// Revision one's facts, spelled out as they are stored.
const BATCH: [&str; 2] = [
    r#"{"began":{"sequence":1,"producer":{"step_id":"review","item_index":null,"iteration_index":null,"attempt":1}}}"#,
    r#"{"spent":{"sequence":1,"tool_calls":2,"released":true}}"#,
];

/// The execution of every vector.
///
/// # Panics
/// Panics when a static UUID is not version 7.
pub(crate) fn key() -> HistoryKey {
    let id = |last: u128| Uuid::from_u128(0x0189_0000_0000_7000_8000_0000_0000_0000 + last);
    HistoryKey {
        tenant: DataTenantId::new(id(0xa)).expect("a tenant id"),
        execution: ExecutionId::new(id(0xb)).expect("an execution id"),
        admission_at: DateTime::UNIX_EPOCH,
    }
}

/// The pinned input [`INPUT`] stores.
///
/// # Panics
/// Panics when the static input does not decode.
pub(crate) fn admission() -> Admission {
    serde_json::from_str(INPUT).expect("the static input decodes")
}

/// Everything `facts` captured, on `ledger`.
pub(crate) fn captured(ledger: &ByteLedger, facts: &[Fact<'_>]) -> Facts {
    let mut captured = Facts::new(ledger);
    for fact in facts {
        assert!(captured.capture_if(fact, |_, _| true));
    }
    captured
}

/// The first `review` attempt starting as entry `sequence`.
///
/// # Panics
/// Panics when the static step is not a task ID.
pub(crate) fn began(sequence: i64) -> Fact<'static> {
    let review = TaskId::new("review").expect("task id");
    Fact::Began {
        sequence,
        producer: Cow::Owned(Producer::plain(&review, 1)),
    }
}

/// The attempt of entry `sequence` giving itself back after two tool
/// requests.
pub(crate) const fn released(sequence: i64) -> Fact<'static> {
    Fact::Spent {
        sequence,
        tool_calls: 2,
        released: true,
    }
}

/// A session turn of more than two frames whose members are not in
/// alphabetical order.
pub(crate) fn turn() -> Fact<'static> {
    Fact::Turn {
        session: Cow::Borrowed("s"),
        turn: Cow::Owned(json!({ "z": 1, "a": "x".repeat(600_000) })),
    }
}

/// The three revisions of the vectors and the chain each one ends.
///
/// # Panics
/// Panics when a static revision cannot be offered.
pub(crate) fn revisions(ledger: &ByteLedger) -> Vec<(Candidate, Chain)> {
    let input = Candidate::input(key(), &admission(), ledger).expect("the input fits");
    let mut chain = input.chain();
    let mut revisions = vec![(input, chain)];
    for facts in [vec![began(1), released(1)], vec![turn()]] {
        let next = chain.next(captured(ledger, &facts)).expect("a batch fits");
        chain = next.chain();
        revisions.push((next, chain));
    }
    revisions
}

/// The bytes `facts` make as one payload.
fn payload(facts: &[&str]) -> Vec<u8> {
    facts
        .iter()
        .flat_map(|fact| {
            let length = (fact.len() as u64).to_be_bytes();
            length.into_iter().chain(fact.bytes())
        })
        .collect()
}

/// The input, a batch and a batch of three frames have exactly the bytes,
/// digests, framing and frame identities an independent implementation of
/// the documented encoding computed, on every platform and for every retry.
///
/// # Panics
/// Panics when any of them differs.
#[test]
fn revisions_match_independent_vectors() {
    let revisions = revisions(&ByteLedger::new(u64::MAX));
    let vectors: [(&str, &[&str]); 3] = [
        (
            "1ed211534ca4fecbec6a22e1499e9be1dd9da9fd8a2c1a29081845e18c0641dd",
            &["7b771212317b8410bb553285cadb18df"],
        ),
        (
            "1e5e5549eaa289fc7181376059ac37aa29df5a1b0d98ce291eb90d2e0fbd5d8c",
            &["5dee131175d38476a1a9abd91ccb4aef"],
        ),
        (
            "1923601c46413835faf23a950187b17f0a30511cddd74620ae29c6712461d467",
            &[
                "71710f8241a8847ab66a328acfa9026f",
                "1b388388db6084ec94b68fb92cacb353",
                "7c021d8cd046887fa4a70b0781fd2cd0",
            ],
        ),
    ];
    for (revision, ((candidate, _), (digest, ids))) in revisions.iter().zip(vectors).enumerate() {
        assert_eq!(candidate.pointer().digest.to_string(), digest, "{revision}");
        for _ in 0..2 {
            let offered: Vec<_> = candidate
                .frames()
                .map(|frame| frame.id().simple().to_string())
                .collect();
            assert_eq!(offered, ids, "{revision}");
        }
    }
    let stored = |at: usize| -> Vec<Vec<u8>> {
        let frames = revisions[at].0.frames();
        frames.map(|frame| frame.bytes.into_owned()).collect()
    };
    assert_eq!(stored(0), [payload(&[INPUT])]);
    assert_eq!(stored(1), [payload(&BATCH)]);
    let sizes: Vec<_> = stored(2).iter().map(Vec::len).collect();
    assert_eq!(sizes, [FRAME_BYTES, FRAME_BYTES, 600_054 - 2 * FRAME_BYTES]);
}

/// The same facts have another digest and other frame identities under
/// another tenant, execution, input or predecessor, in another order, and as
/// another revision, so none of them can stand in for a selected revision.
///
/// # Panics
/// Panics when two of them share an identity.
#[test]
fn every_bound_field_changes_the_identity() {
    let ledger = ByteLedger::new(u64::MAX);
    let (input, chain) = revisions(&ledger).swap_remove(0);
    let other = wyrd_spec::auth::Sha256Hex::digest(b"other");
    let parent = Parent {
        predecessor: input.pointer().digest,
        input: input.pointer().digest,
    };
    let facts = [began(1), released(1)];
    let offer = |key, revision, parent, facts: &[Fact<'_>]| {
        Candidate::new(
            key,
            revision,
            Some(parent),
            captured(&ledger, facts),
            Extent::default(),
        )
        .expect("fits")
    };
    let foreign_tenant = HistoryKey {
        tenant: DataTenantId::new_v7(),
        ..key()
    };
    let foreign_execution = HistoryKey {
        execution: ExecutionId::new_v7(),
        ..key()
    };
    let foreign_input = Parent {
        input: other,
        ..parent
    };
    let foreign_predecessor = Parent {
        predecessor: other,
        ..parent
    };
    let reversed = [released(1), began(1)];
    let candidates = [
        chain.next(captured(&ledger, &facts)).expect("fits"),
        offer(foreign_tenant, 1, parent, &facts),
        offer(foreign_execution, 1, parent, &facts),
        offer(key(), 2, parent, &facts),
        offer(key(), 1, foreign_input, &facts),
        offer(key(), 1, foreign_predecessor, &facts),
        offer(key(), 1, parent, &reversed),
    ];
    for (at, one) in candidates.iter().enumerate() {
        for another in &candidates[at + 1..] {
            assert_ne!(one.pointer().digest, another.pointer().digest);
            assert!(
                one.frames()
                    .zip(another.frames())
                    .all(|(a, b)| a.id() != b.id())
            );
        }
    }
}

/// Accepted route overrides are recorded with the input, and an input without
/// any is stored as it always was.
///
/// # Panics
/// Panics when an override is lost or an absent one is spelled out.
#[test]
fn accepted_routes_are_recorded_only_when_there_are_some() {
    let mut input = admission();
    assert_eq!(
        serde_json::to_string(&input).expect("the input serializes"),
        INPUT
    );
    let route = json!({"kind": "wyrd_gateway", "deployment": "openai"});
    input.routes.insert(
        TaskId::new("review").expect("task id"),
        serde_json::from_value(route.clone()).expect("a route"),
    );
    let stored = serde_json::to_value(&input).expect("the input serializes");
    assert_eq!(stored["routes"], json!({ "review": route }));
    let read: Admission = serde_json::from_value(stored).expect("the input decodes");
    assert_eq!(read.routes, input.routes);
}
