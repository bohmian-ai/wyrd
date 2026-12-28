//! Resolution from the decoded rows of each level's read, which the selected
//! journeys prove against stored ones.

use std::borrow::Cow;
use std::sync::Arc;

use arrow::array::{ArrayRef, LargeBinaryArray, StringArray};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;
use uuid::Uuid;
use vala_verify_history::{Candidate, FRAME_BYTES, Fact, Facts, SelectionRange};
use wyrd_spec::verification::state::TerminalSelection;

use super::*;

/// Every text column of a read.
const COLUMNS: [&str; 25] = [
    "execution_id",
    "admission_at",
    "input_digest",
    "lifecycle_version",
    "status",
    "accepted_revision",
    "accepted_digest",
    "disposition",
    "error_code",
    "error_message",
    "result_id",
    "verdict",
    "started_at",
    "ended_at",
    "subject_card_uid",
    "subject_kind",
    "subject_name",
    "kind",
    "format",
    "sequence",
    "digest",
    "predecessor_digest",
    "facts",
    "ordinal",
    "frames",
];

/// When every fixture result started and ended.
const AT: &str = "1970-01-01T00:00:01Z";

/// One stored row: its text by column and its payload.
#[derive(Clone)]
struct Row {
    /// The execution it is of.
    execution: ExecutionId,
    /// Its place in the statement.
    part: u8,
    /// Its text columns.
    text: BTreeMap<&'static str, String>,
    /// Its payload.
    data: Option<Vec<u8>>,
}

/// What a tenant stored of some sources.
#[derive(Clone)]
struct Store {
    /// The tenant.
    tenant: DataTenantId,
    /// Every row, those of one part by ingest.
    rows: Vec<Row>,
}

impl Store {
    /// Nothing stored.
    fn new() -> Self {
        Self {
            tenant: DataTenantId::new_v7(),
            rows: Vec::new(),
        }
    }

    /// Store an execution admitted with `inputs` from `source`, and return
    /// its input.
    ///
    /// # Panics
    /// Panics when the input is not valid.
    fn admit(&mut self, inputs: Value, source: Option<Source>) -> Candidate {
        let card = |name: &str| json!({"kind": "Verifier", "name": name, "version": "1.0.0", "uid": Uuid::now_v7()});
        let identity = json!({"verifier": card("chat"), "subject": card("subject")});
        let admission = Admission {
            identity: serde_json::from_value(identity).expect("an identity"),
            inputs: serde_json::from_value(inputs).expect("inputs"),
            routes: BTreeMap::new(),
            source,
        };
        let key = HistoryKey {
            tenant: self.tenant,
            execution: ExecutionId::new_v7(),
            admission_at: DateTime::<Utc>::UNIX_EPOCH + TimeDelta::seconds(1),
        };
        let input = Candidate::input(key, &admission, &ByteLedger::new(u64::MAX));
        let input = input.expect("an input");
        self.frames(1, &input);
        input
    }

    /// Store an execution supplied with `turn`.
    fn turn(&mut self, turn: &Value) -> Candidate {
        self.admit(json!({"turn": {"kind": "json", "value": turn}}), None)
    }

    /// End the execution of `input` with an outcome judging `answered`, and
    /// publish it, beside a sibling that lost.
    ///
    /// # Panics
    /// Panics when the outcome is not valid.
    fn win(&mut self, input: &Candidate, answered: &str) -> VerificationResultId {
        let end = |outcome: &str| {
            let result = VerificationResultId::new_v7();
            let selected: TerminalSelection = serde_json::from_value(json!({
                "result_id": result, "started_at": AT, "ended_at": AT,
                "outcome": {"verdict": "passed", "steps": [], "evidence": {}, "requirements": [{
                    "id": "answered", "statement": "", "outcome": outcome, "reason": "",
                    "check": {"kind": "assert", "path": "inputs.turn", "operator": "equals", "expected": 1},
                }]},
            }))
            .expect("a selection");
            let mut facts = Facts::new(&ByteLedger::new(u64::MAX));
            facts.capture_if(&Fact::Selected(Cow::Owned(selected)), |_, _| true);
            (result, input.chain().next(facts).expect("a revision"))
        };
        let (_, lost) = end("inconclusive");
        let (result, won) = end(answered);
        self.frames(2, &lost);
        self.frames(2, &won);
        let mut version = Self::version(input, 2, "completed");
        version.text.extend([
            ("accepted_revision", won.pointer().revision.to_string()),
            ("accepted_digest", won.pointer().digest.to_string()),
            ("disposition", "result".to_owned()),
            ("result_id", result.to_string()),
            ("verdict", "passed".to_owned()),
            ("started_at", AT.to_owned()),
            ("ended_at", AT.to_owned()),
        ]);
        self.rows.push(version);
        result
    }

    /// Publish that the execution of `input` was refused, for `reason`, before
    /// it activated one.
    fn refuse(&mut self, input: &Candidate, reason: &str) {
        let mut version = Self::version(input, 1, "errored");
        version.text.remove("input_digest");
        version.text.extend([
            ("disposition", "error".to_owned()),
            ("error_code", "WYRD_VERIFICATION_429_QUEUE_FULL".to_owned()),
            ("error_message", reason.to_owned()),
        ]);
        self.rows.push(version);
    }

    /// Lifecycle `version` of the execution of `input`, in `status`.
    fn version(input: &Candidate, version: i64, status: &str) -> Row {
        let key = input.chain().key();
        Row {
            execution: key.execution,
            part: 0,
            text: BTreeMap::from([
                ("execution_id", key.execution.to_string()),
                ("admission_at", key.admission_at.to_rfc3339()),
                ("lifecycle_version", version.to_string()),
                ("status", status.to_owned()),
                ("input_digest", input.pointer().digest.to_string()),
            ]),
            data: None,
        }
    }

    /// Store every frame of `revision` in `part`.
    fn frames(&mut self, part: u8, revision: &Candidate) {
        for frame in revision.frames() {
            let header = frame.header;
            let kind = header.parent.map_or("input", |_| "progress");
            let mut text = BTreeMap::from([
                ("execution_id", header.key.execution.to_string()),
                ("admission_at", header.key.admission_at.to_rfc3339()),
                ("kind", kind.to_owned()),
                ("format", header.format.to_string()),
                ("sequence", header.pointer.revision.to_string()),
                ("digest", header.pointer.digest.to_string()),
                ("facts", header.facts.to_string()),
                ("ordinal", frame.ordinal.to_string()),
                ("frames", frame.frames.to_string()),
            ]);
            if let Some(parent) = header.parent {
                text.insert("predecessor_digest", parent.predecessor.to_string());
                text.insert("input_digest", parent.input.to_string());
            }
            self.rows.push(Row {
                execution: header.key.execution,
                part,
                text,
                data: Some(frame.bytes.into_owned()),
            });
        }
    }

    /// Take the last row of `part` out of the store, as one not visible yet.
    ///
    /// # Panics
    /// Panics when it has none.
    fn hide(&mut self, part: u8) {
        let last = self.rows.iter().rposition(|row| row.part == part);
        self.rows.remove(last.expect("a row"));
    }

    /// Resolve `selector` from these rows, charging `ledger`, and return the
    /// executions whose input and whose result each level asked for.
    ///
    /// # Panics
    /// Panics when a row does not make a batch.
    fn resolve(
        &self,
        ledger: &ByteLedger,
        selector: &GroupSelector,
    ) -> (Result<Slots, StateError>, Vec<[Vec<ExecutionId>; 2]>) {
        let mut asked = Vec::new();
        let slots = (|| {
            let mut pinned = Pinned::new(self.tenant, ledger, selector)?;
            while let Some(mut level) = pinned.level()? {
                let inputs: Vec<_> = level.inputs.keys().copied().collect();
                let results: Vec<_> = level.results.keys().copied().collect();
                for part in 0..=2 {
                    let wanted = match part {
                        0 => [&inputs[..], &results].concat(),
                        1 => inputs.clone(),
                        _ => results.clone(),
                    };
                    for row in self.rows.iter().filter(|row| row.part == part) {
                        if wanted.contains(&row.execution) {
                            level.take(&row.batch())?;
                        }
                    }
                }
                asked.push([inputs, results]);
                pinned.hold(level.finish()?);
            }
            pinned.slots()
        })();
        (slots, asked)
    }
}

impl Row {
    /// This row as a batch of its own.
    ///
    /// # Panics
    /// Never: every column holds one row.
    fn batch(&self) -> RecordBatch {
        let text = COLUMNS.map(|name| {
            let cell = StringArray::from(vec![self.text.get(name).cloned()]);
            (name, Arc::new(cell) as ArrayRef, true)
        });
        let data: ArrayRef = Arc::new(LargeBinaryArray::from(vec![self.data.as_deref()]));
        RecordBatch::try_from_iter_with_nullable(text.into_iter().chain([(DATA, data, true)]))
            .expect("one row")
    }
}

/// The execution of `input`.
fn id(input: &Candidate) -> ExecutionId {
    input.chain().key().execution
}

/// One listed source with its selected result.
type Named<'c> = (&'c Candidate, Option<VerificationResultId>);

/// A selection whose slots each list the named field of `sources`.
///
/// # Panics
/// Panics when a slot name or reference is not valid.
fn selecting(slots: &[(&str, &str, &[Named<'_>])]) -> GroupSelector {
    let slots = slots.iter().map(|(slot, field, sources)| {
        let executions = sources.iter().map(|(input, result_id)| SourceRef {
            execution_id: id(input),
            result_id: *result_id,
        });
        let reference = json!(format!("verifiers.chat.{field}"));
        let selection = SlotSelection {
            reference: serde_json::from_value(reference).expect("a source"),
            executions: executions.collect(),
        };
        (SlotName::new(*slot).expect("a slot"), selection)
    });
    GroupSelector {
        range: SelectionRange {
            start: DateTime::UNIX_EPOCH,
            end: DateTime::UNIX_EPOCH,
        },
        slots: slots.collect(),
    }
}

/// `lists` as JSON by slot.
fn shown(slots: &Slots) -> Value {
    let lists = slots.lists.iter().map(|(slot, list)| match list {
        InputDeclaration::Json { value } => (slot.to_string(), value.clone()),
        other => panic!("a slot is a list: {other:?}"),
    });
    Value::Object(lists.collect())
}

/// Two groups that select the same turns, one of which the selection also
/// lists itself, cost one read a level and no source twice. Each slot has its
/// sources in pinned order, as often as they are listed: a supplied value
/// though its execution was refused or never published, null for an input not
/// supplied and for a source no result was selected of, and the outcome the
/// named result holds, not the one that lost.
///
/// # Panics
/// Panics when a level asks for anything already read or not needed, a list
/// differs, or memory is uncharged or kept.
#[test]
fn a_nested_source_is_read_once_and_listed_wherever_it_is_named() {
    let mut store = Store::new();
    let traced = json!({"turn": {"kind": "trace", "trace_id": "0af7651916cd43dd8448eb211c80319c"}});
    let first = store.admit(traced, None);
    let shared = store.turn(&json!({"answer": "yes", "turn": 2}));
    let result = store.win(&shared, "failed");
    let refused = store.turn(&json!({"answer": "refused"}));
    store.refuse(&refused, "full");
    let unread = store.admit(json!({}), None);
    let turns = [(&shared, Some(result)), (&refused, None)];
    let nested = selecting(&[("turns", "inputs.turn", &turns)]);
    let groups = [(); 2].map(|()| store.admit(json!({}), Some(Source::Group(nested.clone()))));
    let selector = selecting(&[
        (
            "again",
            "inputs.turn",
            &[
                (&shared, None),
                (&first, None),
                (&shared, None),
                (&unread, None),
            ],
        ),
        (
            "answered",
            "requirements.answered.outcome",
            &[(&unread, None), (&shared, Some(result))],
        ),
        (
            "chained",
            "inputs.turns",
            &[(&groups[1], None), (&groups[0], None)],
        ),
        ("unknown", "inputs.absent", &[(&groups[0], None)]),
    ]);

    let ledger = ByteLedger::new(u64::MAX);
    let (slots, asked) = store.resolve(&ledger, &selector);
    let slots = slots.expect("every source is visible");
    let mut inputs = [&first, &shared, &unread, &groups[0], &groups[1]].map(id);
    inputs.sort_unstable();
    assert_eq!(
        asked,
        [
            [inputs.to_vec(), vec![id(&shared)]],
            [vec![id(&refused)], vec![]]
        ]
    );
    let turn = json!({"answer": "yes", "turn": 2});
    let list = json!([turn, {"answer": "refused"}]);
    assert_eq!(
        shown(&slots),
        json!({
            "again": [turn, "0af7651916cd43dd8448eb211c80319c", turn, null],
            "answered": [null, "failed"],
            "chained": [list, list],
            "unknown": [null],
        })
    );
    assert_eq!(
        ledger.used(),
        slots.memory.bytes(),
        "only the lists are held"
    );
    let bytes = serde_json::to_vec(&shown(&slots)).expect("JSON").len();
    assert!(ledger.used() > bytes as u64, "every copy is charged");
    drop(slots);
    assert_eq!(ledger.used(), 0, "the lists' memory is returned");
}

/// A source whose input frame, winning frame or published end is held back
/// makes the whole selection unreadable, and one whose published end names
/// another result a contradiction. Once the frame is stored a process without
/// room for it is only busy, and with room the original lists are read. No
/// refusal keeps memory.
///
/// # Panics
/// Panics when a partial selection resolves, or pressure is another failure or
/// keeps memory.
#[test]
fn a_selection_is_whole_or_deferred() {
    let mut store = Store::new();
    let answer = json!({"answer": "x".repeat(FRAME_BYTES)});
    let source = store.turn(&answer);
    let result = store.win(&source, "passed");
    let selector = selecting(&[
        (
            "answered",
            "requirements.answered.outcome",
            &[(&source, Some(result))],
        ),
        ("turns", "inputs.turn", &[(&source, Some(result)); 2]),
    ]);
    let expected = json!({"answered": ["passed"], "turns": [answer, answer]});

    let ledger = ByteLedger::new(u64::MAX);
    let (whole, _) = store.resolve(&ledger, &selector);
    assert_eq!(shown(&whole.expect("it is whole")), expected);
    let needed = ledger.peak();
    // The decoded input and a copy of it for each time it is listed.
    let read_and_copied = 3 * FRAME_BYTES as u64;
    assert!(needed > read_and_copied, "{needed} bytes at once");

    for part in 0..=2 {
        let mut partial = store.clone();
        partial.hide(part);
        let (read, _) = partial.resolve(&ledger, &selector);
        assert!(
            matches!(read, Err(StateError::Unavailable(_))),
            "without part {part}: {read:?}"
        );
        assert_eq!(ledger.used(), 0, "part {part}");
    }

    let tight = ByteLedger::new(needed);
    for held in [needed / 4, needed / 2, needed - 1] {
        let taken = tight.try_charge(held).expect("other work holds memory");
        let (read, _) = store.resolve(&tight, &selector);
        assert!(matches!(read, Err(StateError::Busy)), "{held}: {read:?}");
        assert_eq!(tight.used(), taken.bytes(), "a refused read keeps memory");
    }
    let (read, _) = store.resolve(&tight, &selector);
    assert_eq!(shown(&read.expect("there is room again")), expected);
    assert_eq!(tight.used(), 0);

    let another = selecting(&[(
        "answered",
        "requirements.answered.outcome",
        &[(&source, Some(VerificationResultId::new_v7()))],
    )]);
    let (read, _) = store.resolve(&ledger, &another);
    assert!(matches!(read, Err(StateError::Corrupt(_))), "{read:?}");
}

/// Everything kept of many sources is charged before it is: the directories
/// that name them, before anything is read, and each published version with
/// its error text. A process one byte short of either is only busy and keeps
/// nothing, and one with exactly that room reads every source.
///
/// # Panics
/// Panics when a directory or version is uncharged, or a refusal is another
/// failure or keeps memory.
#[test]
fn many_sources_are_charged_before_they_are_kept() {
    /// Sources selected, half of them won and half refused: enough that what
    /// is kept for each one outweighs what a selection costs at any size.
    const SOURCES: usize = 50;
    let mut store = Store::new();
    let reason = "x".repeat(16 * 1024);
    let sources: Vec<_> = (0..SOURCES)
        .map(|turn| {
            let source = store.turn(&json!(turn));
            let result = if turn % 2 == 0 {
                Some(store.win(&source, "passed"))
            } else {
                store.refuse(&source, &reason);
                None
            };
            (source, result)
        })
        .collect();
    let listed: Vec<_> = sources.iter().map(|(source, won)| (source, *won)).collect();
    let selector = selecting(&[
        ("answered", "requirements.answered.outcome", &listed),
        ("turns", "inputs.turn", &listed),
    ]);

    let named = |ledger: &ByteLedger| {
        let mut pinned = Pinned::new(store.tenant, ledger, &selector)?;
        let level = pinned.level()?;
        Ok::<_, StateError>((level.is_some(), ledger.used()))
    };
    let ledger = ByteLedger::new(u64::MAX);
    let (read, directories) = named(&ledger).expect("there is room");
    assert!(read && directories > (SOURCES * size_of::<Entries>()) as u64);
    assert_eq!(ledger.used(), 0);
    let short = ByteLedger::new(directories - 1);
    let refused = named(&short);
    assert!(matches!(refused, Err(StateError::Busy)), "{refused:?}");
    assert_eq!(short.used(), 0, "a refusal keeps memory");

    let peak = |store: &Store| {
        let ledger = ByteLedger::new(u64::MAX);
        let (whole, _) = store.resolve(&ledger, &selector);
        let whole = shown(&whole.expect("it is whole"));
        assert_eq!(whole["turns"], json!((0..SOURCES).collect::<Vec<_>>()));
        assert_eq!(ledger.used(), 0);
        ledger.peak()
    };
    let needed = peak(&store);
    let mut terse = store.clone();
    for row in &mut terse.rows {
        if let Some(reason) = row.text.get_mut("error_message") {
            reason.truncate(1);
        }
    }
    let texts = (SOURCES / 2 * (reason.len() - 1)) as u64;
    assert!(
        needed >= peak(&terse) + texts,
        "a kept reason is not charged"
    );
    let mut repeated = store.clone();
    let versions = store.rows.iter().filter(|row| row.part == 0);
    repeated.rows.extend(versions.cloned());
    assert_eq!(peak(&repeated), needed, "a repeated version stays charged");

    for room in [directories, directories + texts, needed - 1] {
        let tight = ByteLedger::new(room);
        let (read, _) = store.resolve(&tight, &selector);
        assert!(matches!(read, Err(StateError::Busy)), "{room}: {read:?}");
        assert_eq!(tight.used(), 0, "a refused read of {room} keeps memory");
    }
    let tight = ByteLedger::new(needed);
    let (read, _) = store.resolve(&tight, &selector);
    assert!(read.is_ok(), "{:?}", read.err());
    drop(read);
    assert_eq!(tight.used(), 0);
}
