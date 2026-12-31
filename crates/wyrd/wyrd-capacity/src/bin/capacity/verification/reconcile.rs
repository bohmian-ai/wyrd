//! Reads back every execution a run was acknowledged for and judges what
//! Bifrost retained of it.
//!
//! After the last window drained, the acknowledged executions of every
//! window and warmup are sorted and read in slices of [`SLICE`] consecutive
//! ids, [`READERS`] at a time, two statements a slice: the published
//! executions, then their retained inputs and outputs. The first and last
//! slice are open-ended, so together the slices cover everything the tenant
//! ever ran and an execution nobody was acknowledged for is found too.
//! Nothing is sampled: an execution counts as reconciled only when it has
//! exactly one completed summary with the expected verdict from the exact
//! Verifier and subject its arrival named, one input equal to what that
//! arrival sent, and one output whose reconstructed detail is what its
//! Verifier must record.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arrow::array::{Array as _, RecordBatch};
use arrow::compute::cast;
use arrow::datatypes::DataType;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::task::JoinSet;
use tokio::time::Instant;
use wyrd_client::Bifrost;
use wyrd_client::state::WyrdState;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardUid, ExecutionId};
use wyrd_spec::verification::VerificationVerdict;
use wyrd_spec::verification::execution::{RequirementDetails, VerificationOutcome};

use crate::verification::Result;
use crate::verification::run::Op;

/// Acknowledged executions one slice reads back.
const SLICE: usize = 16_384;

/// Slices read at once.
const READERS: usize = 8;

/// How long a slice still missing rows is read again, for publication that
/// trails the drained backlog.
const VISIBLE_WAIT: Duration = Duration::from_secs(10);

/// Pause between two reads of one slice.
const VISIBLE_POLL: Duration = Duration::from_millis(250);

/// The statuses of a published version that a later one replaces.
const UNFINISHED: [&str; 3] = ["pending", "running", "retrying"];

/// Problems a readback names before it only counts.
const NAMED_PROBLEMS: usize = 8;

/// One acknowledged call whose execution must be retained.
#[derive(Debug, Clone, Copy)]
pub(super) struct Owed {
    /// The execution the server answered with.
    pub execution: ExecutionId,
    /// The arrival it answered, which fixes its input, verdict, and detail.
    pub sequence: u64,
    /// The call made.
    pub op: Op,
}

/// The exact Cards every owed execution must name.
#[derive(Debug, Clone)]
pub(super) struct Identities {
    /// The observed Model.
    subject: CardUid,
    /// Each bound Verifier, by name.
    verifiers: BTreeMap<String, CardUid>,
}

impl Identities {
    /// The Model and Verifiers bound in `state`'s pulled bundle; every
    /// application binds the same ones.
    ///
    /// # Errors
    ///
    /// Returns an error when the bundle lacks the Model or resolved no UID
    /// for one of them.
    pub(super) fn of(state: &WyrdState) -> Result<Self> {
        let resolved = |card: &wyrd_spec::reference::CardRef| {
            card.uid
                .clone()
                .ok_or_else(|| format!("the bundle resolved no UID for {}", card.name))
        };
        let mut verifiers = BTreeMap::new();
        for (key, _) in state.cards_of_kind(CardKind::Verifier) {
            let card = state.card_ref_by_key(key)?;
            verifiers.insert(card.name.to_string(), resolved(card)?);
        }
        Ok(Self {
            subject: resolved(state.card_ref("model")?)?,
            verifiers,
        })
    }

    /// Whether `verifier` and `subject` are the Cards an `op` arrival names.
    fn own(&self, op: Op, verifier: &str, subject: &str) -> bool {
        self.subject.to_string() == subject
            && self
                .verifiers
                .get(op.verifier())
                .is_some_and(|uid| uid.to_string() == verifier)
    }
}

/// What a readback found, complete or not.
#[derive(Debug, Clone, Default, Serialize)]
pub(super) struct Reconciled {
    /// Executions acknowledged in every window, warmup included.
    pub expected: u64,
    /// Those retained exactly once with the right verdict, input, and detail.
    pub matched: u64,
    /// Executions retained that no call was acknowledged for.
    pub unexpected: u64,
    /// Encoded response bytes read.
    pub bytes: u64,
    /// Statements run.
    pub statements: u64,
    /// Seconds from the first statement until the last row was judged.
    pub seconds: f64,
    /// Whether every slice was read before the time allowed ran out.
    pub complete: bool,
    /// The first problems found.
    pub problems: Vec<String>,
}

impl Reconciled {
    /// Whether everything owed, and nothing else, was retained.
    pub(super) fn holds(&self) -> bool {
        self.complete && self.unexpected == 0 && self.matched == self.expected
    }
}

/// The retained output of one execution, as `execution_history` returns it.
#[derive(Deserialize)]
struct Output {
    /// Every requirement with the check and tool calls that judged it.
    requirements: Vec<RequirementDetails>,
}

/// What one read of a slice found for one owed execution.
#[derive(Debug, Clone, Default)]
struct Found {
    /// Its published summaries.
    summaries: u32,
    /// Its published verdict.
    verdict: Option<VerificationVerdict>,
    /// Its retained inputs.
    inputs: u32,
    /// Its retained outputs.
    outputs: u32,
    /// Whether a row contradicts its arrival.
    wrong: bool,
}

/// One read of one slice, judged row by row.
struct Slice<'a> {
    /// The Cards they must name.
    cards: &'a Identities,
    /// The executions owed, in id order.
    owed: &'a [Owed],
    /// What was found for each.
    found: Vec<Found>,
    /// Executions retained in the slice's range that are not owed.
    unexpected: u64,
    /// The first problems found.
    problems: Vec<String>,
}

impl<'a> Slice<'a> {
    /// A read of `owed`, sorted by execution, that has seen no row.
    fn new(cards: &'a Identities, owed: &'a [Owed]) -> Self {
        Self {
            cards,
            owed,
            found: vec![Found::default(); owed.len()],
            unexpected: 0,
            problems: Vec::new(),
        }
    }

    /// Names `problem` while there is room.
    fn name(&mut self, problem: impl FnOnce() -> String) {
        if self.problems.len() < NAMED_PROBLEMS {
            self.problems.push(problem());
        }
    }

    /// The position of `execution` among the owed, or `None` for one not owed.
    fn position(&self, execution: &str) -> Option<usize> {
        let execution = execution.parse().ok()?;
        self.owed
            .binary_search_by_key(&execution, |owed| owed.execution)
            .ok()
    }

    /// Judges one published summary: its execution, status, verdict,
    /// Verifier UID, and subject UID. A version published before it
    /// completed trails like a missing row; it never counts as retained.
    fn summary(&mut self, [execution, status, verdict, verifier, subject]: [&str; 5]) {
        let Some(at) = self.position(execution) else {
            self.unexpected += 1;
            self.name(|| format!("execution {execution} was never acknowledged"));
            return;
        };
        self.found[at].summaries += 1;
        let verdict = (status == "completed")
            .then(|| serde_json::from_value(Value::from(verdict)).ok())
            .flatten();
        if verdict.is_none() {
            self.found[at].wrong |= !UNFINISHED.contains(&status);
            self.name(|| {
                format!("execution {execution} is `{status}`, not completed with a verdict")
            });
        }
        self.found[at].verdict = verdict;
        if !self.cards.own(self.owed[at].op, verifier, subject) {
            self.found[at].wrong = true;
            self.name(|| {
                format!("execution {execution} names Verifier {verifier} and subject {subject}")
            });
        }
    }

    /// Judges one retained `input` or `output` row holding `document`. Rows
    /// arrive after the slice's summaries, whose verdict completes an
    /// output's outcome.
    fn history(&mut self, execution: &str, kind: &str, document: &str) {
        let Some(at) = self.position(execution) else {
            self.unexpected += 1;
            self.name(|| format!("execution {execution} was never acknowledged"));
            return;
        };
        let Owed { sequence, op, .. } = self.owed[at];
        let right = if kind == "input" {
            self.found[at].inputs += 1;
            serde_json::from_str::<Value>(document)
                .is_ok_and(|inputs| op.retained(sequence, &inputs))
        } else {
            self.found[at].outputs += 1;
            let Some(verdict) = self.found[at].verdict else {
                return;
            };
            serde_json::from_str::<Output>(document).is_ok_and(|output| {
                op.recorded(&output.requirements)
                    && op.expected(
                        sequence,
                        &VerificationOutcome {
                            verdict,
                            requirements: output
                                .requirements
                                .into_iter()
                                .map(|requirement| requirement.result)
                                .collect(),
                        },
                    )
            })
        };
        if !right {
            self.found[at].wrong = true;
            self.name(|| {
                format!("execution {execution}: arrival {sequence}'s {kind} is not its own")
            });
        }
    }

    /// Whether some owed execution still lacks a row or its completion and
    /// nothing else is wrong, so another read may complete it.
    fn trails(&self) -> bool {
        self.unexpected == 0
            && self.found.iter().all(|found| !found.wrong)
            && self.found.iter().any(|found| {
                found.verdict.is_none() || found.summaries.min(found.inputs).min(found.outputs) == 0
            })
    }

    /// Counts the owed executions found exactly once and right, and names
    /// those that were not.
    fn close(mut self) -> (u64, u64, Vec<String>) {
        let mut reconciled = 0;
        for (owed, found) in self.owed.iter().zip(std::mem::take(&mut self.found)) {
            let counts = [found.summaries, found.inputs, found.outputs];
            if counts == [1, 1, 1] && found.verdict.is_some() && !found.wrong {
                reconciled += 1;
            } else if counts != [1, 1, 1] {
                self.name(|| {
                    format!(
                        "execution {} has {} summaries, {} inputs, and {} outputs",
                        owed.execution, counts[0], counts[1], counts[2]
                    )
                });
            }
        }
        (reconciled, self.unexpected, self.problems)
    }
}

/// The readback shared by its [`READERS`].
struct Readback {
    /// The reader of the benchmark tenant.
    bifrost: Bifrost,
    /// The Cards everything owed must name.
    cards: Identities,
    /// Everything owed, in id order.
    owed: Vec<Owed>,
    /// The next slice to read.
    next: AtomicUsize,
    /// Bytes read so far, kept when time runs out inside a slice.
    bytes: AtomicU64,
    /// Statements run so far.
    statements: AtomicU64,
    /// The slices judged so far.
    total: Mutex<Reconciled>,
}

impl Readback {
    /// Runs `sql` and hands every row's text columns to `row`.
    ///
    /// # Errors
    ///
    /// Returns a refused or broken query, or a column that is not text.
    async fn rows(&self, sql: &str, mut row: impl FnMut(&[&str])) -> Result<()> {
        self.statements.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.bifrost.stream(sql, &[], None).await?;
        let mut read = 0;
        while let Some(batch) = stream.next_batch().await? {
            let bytes = stream.encoded_bytes();
            self.bytes
                .fetch_add((bytes - read) as u64, Ordering::Relaxed);
            read = bytes;
            each(&batch, &mut row)?;
        }
        Ok(())
    }

    /// Reads and judges the slice starting at `from`, again while it only
    /// trails its publication, and adds it to the total.
    ///
    /// # Errors
    ///
    /// Returns a [`Self::rows`] failure.
    async fn slice(&self, from: usize) -> Result<()> {
        let to = (from + SLICE).min(self.owed.len());
        let from_id = match from {
            0 => String::new(),
            _ => format!(" AND execution_id >= '{}'", self.owed[from].execution),
        };
        let to_id = self.owed.get(to).map_or_else(String::new, |following| {
            format!(" AND execution_id < '{}'", following.execution)
        });
        let range = format!("TRUE{from_id}{to_id}");
        let summaries = format!(
            "SELECT execution_id, status, verdict, verifier_card_uid, subject_card_uid FROM bifrost.verification.executions WHERE {range}"
        );
        let history = format!(
            "SELECT execution_id, kind, CASE WHEN kind = 'input' THEN to_json(inputs) ELSE to_json(output) END \
             FROM bifrost.verification.execution_history WHERE {range} AND kind <> 'progress'"
        );
        let until = Instant::now() + VISIBLE_WAIT;
        let slice = loop {
            let mut slice = Slice::new(&self.cards, &self.owed[from..to]);
            self.rows(&summaries, |row| {
                slice.summary([row[0], row[1], row[2], row[3], row[4]]);
            })
            .await?;
            self.rows(&history, |row| slice.history(row[0], row[1], row[2]))
                .await?;
            if !slice.trails() || Instant::now() >= until {
                break slice;
            }
            tokio::time::sleep(VISIBLE_POLL).await;
        };
        let (matched, unexpected, problems) = slice.close();
        let mut total = self.total();
        total.matched += matched;
        total.unexpected += unexpected;
        let room = NAMED_PROBLEMS.saturating_sub(total.problems.len());
        total.problems.extend(problems.into_iter().take(room));
        Ok(())
    }

    /// Reads slices until none is left.
    ///
    /// # Errors
    ///
    /// Returns the first [`Self::slice`] failure.
    async fn read(&self) -> Result<()> {
        loop {
            let from = self.next.fetch_add(SLICE, Ordering::Relaxed);
            if from >= self.owed.len() {
                return Ok(());
            }
            self.slice(from).await?;
        }
    }

    /// The running total.
    fn total(&self) -> std::sync::MutexGuard<'_, Reconciled> {
        self.total.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Hands each row of `batch` to `row` as text; a null is empty.
///
/// # Errors
///
/// Returns the cast failure of a column that is not text.
fn each(batch: &RecordBatch, row: &mut impl FnMut(&[&str])) -> Result<()> {
    let columns = batch
        .columns()
        .iter()
        .map(|column| cast(column, &DataType::LargeUtf8))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let columns: Vec<_> = columns
        .iter()
        .map(arrow::array::AsArray::as_string::<i64>)
        .collect();
    let mut texts = Vec::with_capacity(columns.len());
    for index in 0..batch.num_rows() {
        texts.clear();
        texts.extend(columns.iter().map(|column| {
            if column.is_null(index) {
                ""
            } else {
                column.value(index)
            }
        }));
        row(&texts);
    }
    Ok(())
}

/// Reads back everything `owed` of `cards` through `bifrost` until done or
/// `deadline`, and returns what was found by then; one that ran out of time is not
/// [`Reconciled::complete`] and keeps its counts.
pub(super) async fn reconcile(
    bifrost: Bifrost,
    cards: Identities,
    mut owed: Vec<Owed>,
    deadline: Instant,
) -> Reconciled {
    let started = Instant::now();
    owed.sort_unstable_by_key(|owed| owed.execution);
    let mut problems = Vec::new();
    if let Some(pair) = owed
        .windows(2)
        .find(|pair| pair[0].execution == pair[1].execution)
    {
        problems.push(format!(
            "execution {} was acknowledged twice",
            pair[0].execution
        ));
    }
    let twice = !problems.is_empty();
    let readback = Arc::new(Readback {
        bifrost,
        cards,
        total: Mutex::new(Reconciled {
            expected: owed.len() as u64,
            problems,
            ..Reconciled::default()
        }),
        owed,
        next: AtomicUsize::new(0),
        bytes: AtomicU64::new(0),
        statements: AtomicU64::new(0),
    });
    let mut readers = JoinSet::new();
    for _ in 0..READERS {
        let readback = Arc::clone(&readback);
        readers.spawn(async move { readback.read().await.map_err(|error| error.to_string()) });
    }
    let finished = tokio::time::timeout_at(deadline, async {
        let mut finished = !twice;
        while let Some(joined) = readers.join_next().await {
            let outcome = joined.unwrap_or_else(|error| Err(error.to_string()));
            if let Err(error) = outcome {
                finished = false;
                readback
                    .total()
                    .problems
                    .push(format!("a slice could not be read: {error}"));
            }
        }
        finished
    })
    .await;
    readers.shutdown().await;
    let mut total = readback.total().clone();
    if finished.is_err() {
        total
            .problems
            .push("the drain and capture allowance ran out before every slice was read".to_owned());
    }
    total.complete = finished.unwrap_or(false);
    total.bytes = readback.bytes.load(Ordering::Relaxed);
    total.statements = readback.statements.load(Ordering::Relaxed);
    total.seconds = started.elapsed().as_secs_f64();
    total
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use wyrd_spec::ids::{CardUid, ExecutionId};

    use super::{Identities, Owed, Slice};
    use crate::verification::run::Op;
    use crate::verification::workload::{
        AGENTS, CANONICAL, CANONICAL_VERIFIER, SINGLE, SINGLE_VERIFIER, canonical_context, failing,
    };

    /// A Card UID nothing else has.
    fn uid() -> CardUid {
        CardUid::from_uuid(ExecutionId::new_v7().as_uuid()).expect("a UUIDv7")
    }

    /// The Cards a tenant resolved: the Model and both Verifiers.
    fn cards() -> Identities {
        Identities {
            subject: uid(),
            verifiers: [SINGLE_VERIFIER, CANONICAL_VERIFIER]
                .map(|name| (name.to_owned(), uid()))
                .into(),
        }
    }

    /// The right summary of `owed`, whose execution prints as `id`, naming
    /// the exact `verifier` and `subject`.
    fn summary<'a>(owed: &Owed, id: &'a str, [verifier, subject]: [&'a str; 2]) -> [&'a str; 5] {
        let verdict = if failing(owed.sequence) {
            "failed"
        } else {
            "passed"
        };
        [id, "completed", verdict, verifier, subject]
    }

    /// The UIDs of `op`'s Verifier and the subject in `cards`.
    fn named(cards: &Identities, op: Op) -> [String; 2] {
        [
            cards.verifiers[op.verifier()].to_string(),
            cards.subject.to_string(),
        ]
    }

    /// `count` executions owed for `op`'s arrivals `0..count`, in id order.
    fn owed(op: Op, count: u64) -> Vec<Owed> {
        let mut owed: Vec<Owed> = (0..count)
            .map(|sequence| Owed {
                execution: ExecutionId::new_v7(),
                sequence,
                op,
            })
            .collect();
        owed.sort_unstable_by_key(|owed| owed.execution);
        owed
    }

    /// The retained output of arrival `sequence` of `op`, each Agent having
    /// run `calls` clean `code.run` operations; each check is the one the
    /// benchmark's own Verifier Card declares.
    ///
    /// # Panics
    ///
    /// Panics when the Card is not valid.
    fn output(op: Op, sequence: u64, calls: usize) -> Value {
        let card = if op == Op::Canonical {
            CANONICAL
        } else {
            SINGLE
        };
        let card = serde_json::to_value(
            wyrd_spec::format::yaml::from_str(card).expect("a valid Verifier Card"),
        )
        .expect("json");
        let check = |index: usize| card["spec"]["requirements"][index]["check"].clone();
        let outcome = if failing(sequence) {
            "failed"
        } else {
            "passed"
        };
        let mut requirements = vec![json!({
            "id": "asserted", "statement": "d is yes.", "outcome": outcome,
            "reason": "assert", "citations": [],
            "check": check(0),
        })];
        if op == Op::Canonical {
            requirements.extend(AGENTS.iter().enumerate().map(|(index, agent)| {
                json!({
                    "id": agent, "statement": "reads", "outcome": "passed", "reason": "read",
                    "citations": [{ "slot": "context", "locator": { "json_pointer": "/sequence" } }],
                    "data": { "agent": agent, "sequence": sequence.to_string() },
                    "check": check(index + 1),
                    "tool_calls": vec![json!({
                        "tool": "code.run", "arguments": {}, "output_sha256": "0".repeat(64), "returned_bytes": 1,
                    }); calls],
                })
            }));
        }
        json!({ "evidence": {}, "requirements": requirements, "steps": [] })
    }

    /// The retained input of arrival `sequence`, as a JSON slot is stored.
    fn input(sequence: u64) -> String {
        json!({ "context": { "kind": "json", "value": canonical_context(sequence) } }).to_string()
    }

    /// Reads the right rows of every execution of `owed` but those `skip`
    /// picks into a slice.
    fn read<'a>(
        cards: &'a Identities,
        owed: &'a [Owed],
        skip: impl Fn(&Owed) -> bool,
    ) -> Slice<'a> {
        let mut slice = Slice::new(cards, owed);
        for owed in owed.iter().filter(|owed| !skip(owed)) {
            let id = owed.execution.to_string();
            let [verifier, subject] = named(cards, owed.op);
            slice.summary(summary(owed, &id, [&verifier, &subject]));
            slice.history(&id, "input", &input(owed.sequence));
            slice.history(
                &id,
                "output",
                &output(owed.op, owed.sequence, 1).to_string(),
            );
        }
        slice
    }

    /// Every execution counts: a complete slice of either workload holds, and
    /// one execution lost far past the first few leaves it one short and
    /// worth reading again.
    ///
    /// # Panics
    ///
    /// Panics when a complete slice falls short or a loss is not counted.
    #[test]
    fn one_lost_execution_of_many_is_found() {
        for op in [Op::Assert, Op::Canonical] {
            let (cards, owed) = (cards(), owed(op, 40));
            let (reconciled, unexpected, problems) = read(&cards, &owed, |_| false).close();
            assert_eq!((reconciled, unexpected), (40, 0), "{problems:?}");
            let lost = read(&cards, &owed, |owed| owed.sequence == 33);
            assert!(lost.trails(), "a missing row may still be published");
            let (reconciled, _, problems) = lost.close();
            assert_eq!(reconciled, 39);
            assert!(problems[0].contains("0 summaries"), "{problems:?}");
        }
    }

    /// An execution whose published version is not yet its completion is
    /// read again and never counts as retained, while one that ended without
    /// completing is wrong at once.
    ///
    /// # Panics
    ///
    /// Panics when either reconciles or is waited for wrongly.
    #[test]
    fn an_unfinished_version_is_read_again() {
        let (cards, owed) = (cards(), owed(Op::Assert, 2));
        let id = owed[0].execution.to_string();
        let [verifier, subject] = named(&cards, Op::Assert);
        let judged = summary(&owed[0], &id, [&verifier, &subject])[2];
        for (status, verdict, trails) in [
            ("pending", "", true),
            ("running", "", true),
            ("running", judged, true),
            ("retrying", "", true),
            ("cancelled", "", false),
            ("completed", "", false),
        ] {
            let mut slice = read(&cards, &owed, |other| other.execution == owed[0].execution);
            slice.summary([&id, status, verdict, &verifier, &subject]);
            slice.history(&id, "input", &input(owed[0].sequence));
            slice.history(
                &id,
                "output",
                &output(Op::Assert, owed[0].sequence, 0).to_string(),
            );
            assert_eq!((slice.trails(), slice.close().0), (trails, 1), "{status}");
        }
    }

    /// A row that contradicts its arrival is never reconciled and never
    /// waited for: another arrival's input, a wrong verdict, another Verifier
    /// or subject, an Agent without its tool call, a requirement judged by
    /// the other kind of check, one missing or named otherwise, a second
    /// summary, and an execution nobody was acknowledged for.
    ///
    /// # Panics
    ///
    /// Panics when any of them passes.
    #[test]
    fn contradicting_rows_never_reconcile() {
        let (cards, owed) = (cards(), owed(Op::Canonical, 2));
        let first = *owed.iter().find(|owed| owed.sequence == 0).expect("owed");
        let id = first.execution.to_string();
        let [verifier, subject] = named(&cards, Op::Canonical);
        let right = summary(&first, &id, [&verifier, &subject]);
        let judge = |summary: [&str; 5], input: &str, output: &Value| {
            let mut slice = read(&cards, &owed, |owed| owed.sequence == 0);
            slice.summary(summary);
            slice.history(&id, "input", input);
            slice.history(&id, "output", &output.to_string());
            let trails = slice.trails();
            (slice.close().0, trails)
        };
        let own = output(Op::Canonical, 0, 1);
        assert_eq!(judge(right, &input(0), &own), (2, false));
        assert_eq!(judge(right, &input(2), &own), (1, false), "its input");
        for (at, wrong, what) in [
            (2, "failed".to_owned(), "its verdict"),
            (3, named(&cards, Op::Assert)[0].clone(), "its Verifier"),
            (4, uid().to_string(), "its subject"),
        ] {
            let mut summary = right;
            summary[at] = &wrong;
            assert_eq!(judge(summary, &input(0), &own), (1, false), "{what}");
        }

        let silent = output(Op::Canonical, 0, 0);
        assert_eq!(judge(right, &input(0), &silent), (1, false), "its tools");
        let checks = [0, 1].map(|at| own["requirements"][at]["check"].clone());
        let mut asserted = own.clone();
        asserted["requirements"][1]["check"] = checks[0].clone();
        let mut judged = own.clone();
        judged["requirements"][0]["check"] = checks[1].clone();
        for wrong in [asserted, judged] {
            assert_eq!(judge(right, &input(0), &wrong), (1, false), "a check kind");
        }
        let single = output(Op::Assert, 0, 0);
        let details = |output: &Value| {
            serde_json::from_value::<super::Output>(output.clone())
                .expect("a valid output")
                .requirements
        };
        assert!(Op::Assert.recorded(&details(&single)));
        let mut renamed = single.clone();
        renamed["requirements"][0]["id"] = json!("other");
        assert!(!Op::Assert.recorded(&details(&renamed)), "a requirement id");
        assert!(!Op::Assert.recorded(&details(&own)), "another Verifier's");

        let mut twice = read(&cards, &owed, |_| false);
        twice.summary(right);
        assert_eq!(twice.close().0, 1, "a second summary");
        let mut stray = read(&cards, &owed, |_| false);
        let unknown = ExecutionId::new_v7().to_string();
        stray.summary([&unknown, "completed", "passed", &verifier, &subject]);
        assert_eq!((stray.trails(), stray.close().1), (false, 1));
    }
}
