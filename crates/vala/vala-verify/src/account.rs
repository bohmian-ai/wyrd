//! What one execution's history holds, owes and has promised, within its
//! limits.
//!
//! [`HistoryAccount`] counts bytes and facts from the first moment they are
//! owed: room reserved for a running effect, facts captured but not frozen,
//! and everything frozen or selected. Bytes and facts are limited
//! independently. The settlements an outcome repeats are owed a second time
//! until the terminal decision, and the last [`Extent::CLOSURE`] is never
//! given to anything else, so an execution can always record how it ended.

use std::borrow::Cow;

use vala_verify_agent::session_belongs;
use vala_verify_eval::Growth;
use vala_verify_history::{Admission, Extent, Fact, Facts};
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::card::verifier::{DependsOn, InputSlot, Step, VerifierSpec};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{InvocationSettlement, Producer};
use wyrd_spec::verification::state::{ExecutionState, RecordedApproval};

/// What an outcome repeats of one step or requirement that never settled,
/// beside its own declaration: its field names, status and reason.
const UNSETTLED_BYTES: u64 = 512;

/// The most one growth takes, as reserved for it.
pub struct Need {
    /// What it records; `None` when nothing guarantees a maximum.
    records: Option<Extent>,
    /// What the outcome repeats of it.
    outcome: u64,
    /// The attempt it belongs to; `None` for a scheduling decision.
    producer: Option<Producer>,
}

impl Need {
    /// The most `growth` takes, each fact counted as if recorded alone.
    ///
    /// # Errors
    /// Returns the JSON error when it does not encode.
    pub(crate) fn of(growth: &Growth<'_>) -> Result<Self, serde_json::Error> {
        let settled = |settlement: &InvocationSettlement| {
            Extent::encoded(&Fact::Settled {
                sequence: i64::MAX,
                settlement: Cow::Borrowed(settlement),
            })
        };
        let began = |producer: &Producer| {
            Extent::of(&Fact::Began {
                sequence: i64::MAX,
                producer: Cow::Borrowed(producer),
            })
        };
        Ok(match growth {
            Growth::Attempt(producer) => Self {
                records: Some(began(producer)?),
                outcome: 0,
                producer: Some((*producer).clone()),
            },
            Growth::Settlement(producer, settlement) => {
                let encoded = settled(settlement)?;
                Self {
                    records: Some(Extent::fact(encoded)),
                    outcome: encoded,
                    producer: Some((*producer).clone()),
                }
            }
            Growth::Effect {
                producer,
                settlement,
                bound,
            } => {
                let encoded = settled(settlement)?
                    .saturating_add(bound.map_or(0, |bound| bound.result_bytes));
                // One more than its tool requests: a refused attempt records
                // what it spent once again.
                let spent = Extent::of(&Fact::Spent {
                    sequence: i64::MAX,
                    tool_calls: u32::MAX,
                    released: false,
                })?;
                let began = began(producer)?;
                Self {
                    records: bound.map(|bound| {
                        began
                            .plus(Extent::fact(encoded))
                            .plus(spent.times(u64::from(bound.tool_calls) + 1))
                            .plus(Extent::fact(bound.record_bytes).times(bound.records.into()))
                    }),
                    outcome: encoded,
                    producer: Some((*producer).clone()),
                }
            }
            Growth::Control(control) => Self {
                records: Some(Extent::of(&Fact::Control(Cow::Borrowed(control)))?),
                outcome: 0,
                producer: None,
            },
            Growth::Approvals(occurrences) => {
                let mut records = Extent::default();
                for occurrence in *occurrences {
                    let recorded = RecordedApproval {
                        approval_id: crate::approval_id(
                            wyrd_spec::ids::ExecutionId::new_v7(),
                            occurrence,
                        ),
                        occurrence: occurrence.clone(),
                    };
                    records = records.plus(Extent::of(&Fact::Approval(Cow::Borrowed(&recorded)))?);
                }
                Self {
                    records: Some(records),
                    outcome: 0,
                    producer: None,
                }
            }
        })
    }

    /// Everything it takes.
    fn total(&self) -> Option<Extent> {
        self.records.map(|records| records.plus(owed(self.outcome)))
    }
}

/// `bytes` of a terminal decision already counted as a fact.
const fn owed(bytes: u64) -> Extent {
    Extent { bytes, facts: 0 }
}

/// Whether there is room for a [`Need`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reserved {
    /// It is kept under this id until released.
    Room(u64),
    /// Not beside the rooms still held.
    Later,
    /// Not in the memory the process has now.
    Pressure,
    /// Never: the execution records nothing more but its failure.
    Never,
}

/// Room kept for one growth, less what it already recorded.
struct Room {
    /// Its id.
    id: u64,
    /// The attempt it serves; `None` for a scheduling decision.
    producer: Option<Producer>,
    /// That attempt's sequence, once recorded.
    sequence: Option<i64>,
    /// What remains.
    left: Extent,
}

impl Room {
    /// Whether `fact` is what this room was kept for.
    fn keeps(&self, fact: &Fact<'_>) -> bool {
        let (Some(producer), sequence) = (&self.producer, self.sequence) else {
            return matches!(fact, Fact::Control(_) | Fact::Approval(_));
        };
        match fact {
            Fact::Began { producer: at, .. } => **at == *producer,
            Fact::Spent { sequence: at, .. } | Fact::Settled { sequence: at, .. } => {
                sequence == Some(*at)
            }
            Fact::Published(accepted) => accepted.publication.producer == *producer,
            Fact::Turn { session, .. } => session_belongs(session, producer),
            _ => false,
        }
    }
}

/// One execution's pending facts and its use of a history's limits.
pub struct HistoryAccount {
    /// Facts captured since the last frozen revision.
    facts: Facts,
    /// What every frozen and selected revision takes.
    recorded: Extent,
    /// Bytes the outcome repeats of what settled.
    settled: u64,
    /// Bytes the outcome repeats of the Verifier itself.
    declared: u64,
    /// Rooms still held.
    rooms: Vec<Room>,
    /// The id of the last room.
    last: u64,
    /// Whether something could not be recorded; nothing but a failure is
    /// recorded afterwards.
    exhausted: bool,
    /// What pending facts are charged to.
    ledger: ByteLedger,
}

impl HistoryAccount {
    /// The account of an execution whose selected history takes `recorded`
    /// and makes `state`. No room outlives the claim that held it.
    pub(crate) fn new(ledger: &ByteLedger, recorded: Extent, state: &ExecutionState) -> Self {
        let settled = state
            .invocations
            .iter()
            .filter_map(|record| {
                Extent::encoded(&Fact::Settled {
                    sequence: record.sequence,
                    settlement: Cow::Borrowed(record.settlement.as_ref()?),
                })
                .ok()
            })
            .fold(0, u64::saturating_add);
        Self {
            facts: Facts::new(ledger),
            recorded,
            settled,
            declared: 0,
            rooms: Vec::new(),
            last: 0,
            exhausted: false,
            ledger: ledger.clone(),
        }
    }

    /// Everything recorded, and what the outcome will repeat of it.
    fn used(&self) -> Extent {
        self.recorded
            .plus(self.facts.extent())
            .plus(owed(self.settled.saturating_add(self.declared)))
    }

    /// Everything still promised to rooms other than the one at `except`.
    fn promised(&self, except: Option<usize>) -> Extent {
        self.rooms
            .iter()
            .enumerate()
            .filter(|(at, _)| Some(*at) != except)
            .fold(Extent::default(), |sum, (_, room)| sum.plus(room.left))
    }

    /// Owe what the outcome repeats of `spec`.
    pub(crate) fn declare(&mut self, spec: &VerifierSpec) {
        self.declared = declared_bytes(spec);
    }

    /// Keep room for `need`, whose attempt is recorded as `sequence` if it
    /// already is.
    pub(crate) fn reserve(&mut self, need: &Need, sequence: Option<i64>) -> Reserved {
        let Some(total) = need
            .total()
            .filter(|total| !self.exhausted && self.used().plus(*total).fits(Extent::ORDINARY))
        else {
            self.exhausted = true;
            return Reserved::Never;
        };
        let available = self.ledger.available();
        if available < total.bytes {
            return Reserved::Pressure;
        }
        let promised = self.promised(None).plus(total);
        if !self.used().plus(promised).fits(Extent::ORDINARY) || available < promised.bytes {
            return Reserved::Later;
        }
        self.last += 1;
        self.rooms.push(Room {
            id: self.last,
            producer: need.producer.clone(),
            sequence,
            left: total,
        });
        Reserved::Room(self.last)
    }

    /// Give back what the room `id` did not use.
    pub(crate) fn release(&mut self, id: u64) {
        self.rooms.retain(|room| room.id != id);
    }

    /// Whether something could not be recorded.
    pub(crate) const fn exhausted(&self) -> bool {
        self.exhausted
    }

    /// Keep `fact` and return whether it was recorded: in the room kept for
    /// it, or beside every room.
    pub(crate) fn capture(&mut self, fact: &Fact<'_>) -> bool {
        if self.exhausted {
            return false;
        }
        let own = self.rooms.iter().position(|room| room.keeps(fact));
        let beside = self.used().plus(self.promised(own));
        let left = own.map_or(Extent::default(), |at| self.rooms[at].left);
        let (mut remains, mut repeated) = (left, 0);
        let kept = self.facts.capture_if(fact, |added, encoded| {
            if matches!(fact, Fact::Settled { .. }) {
                repeated = encoded;
            }
            let takes = added.plus(owed(repeated));
            remains = left.less(takes);
            beside.plus(takes).plus(remains).fits(Extent::ORDINARY)
        });
        self.exhausted = !kept;
        if kept {
            self.settled = self.settled.saturating_add(repeated);
            if let Some(at) = own {
                self.rooms[at].left = remains;
                if let Fact::Began { sequence, .. } = fact {
                    self.rooms[at].sequence = Some(*sequence);
                }
            }
        }
        kept
    }

    /// Keep the terminal decision `fact`, which may use what is reserved for
    /// it, and return whether it was recorded.
    pub(crate) fn close(&mut self, fact: &Fact<'_>) -> bool {
        let before = self.recorded.plus(self.facts.extent());
        self.facts
            .capture_if(fact, |added, _| before.plus(added).fits(Extent::LIMIT))
    }

    /// The captured facts as the next revision, counted as recorded from now
    /// on.
    pub(crate) fn freeze(&mut self) -> Facts {
        self.recorded = self.recorded.plus(self.facts.extent());
        std::mem::replace(&mut self.facts, Facts::new(&self.ledger))
    }
}

/// What the outcome of `spec` repeats of its declarations, each at most once
/// outside the settlements that carry them.
fn declared_bytes(spec: &VerifierSpec) -> u64 {
    let blocks = spec.steps.len()
        + spec.requirements.len()
        + spec
            .steps
            .iter()
            .map(|step| step.requirements.len())
            .sum::<usize>();
    Extent::encoded(spec)
        .unwrap_or(u64::MAX)
        .saturating_add(UNSETTLED_BYTES.saturating_mul(blocks as u64))
}

/// Whether `spec` over `input`, whose revision takes `recorded`, could
/// complete within a history's limits if every action it certainly runs
/// answered nothing at once.
pub(crate) fn possible(spec: &VerifierSpec, input: &Admission, recorded: Extent) -> bool {
    spec.steps
        .iter()
        .filter(|step| certain(spec, input, step, 0))
        .filter_map(least)
        .fold(recorded.plus(owed(declared_bytes(spec))), |sum, least| {
            sum.plus(least)
        })
        .fits(Extent::ORDINARY)
}

/// Whether `step` runs whenever everything before it succeeds: it has no
/// condition and no alternatives, and neither has anything it follows. A
/// valid Verifier's steps are acyclic; `depth` ends the walk of any other.
fn certain(spec: &VerifierSpec, input: &Admission, step: &Step, depth: usize) -> bool {
    let supplied = |slot| {
        input.inputs.contains_key(slot) || spec.inputs.get(slot).is_some_and(InputSlot::is_deferred)
    };
    let named = |id: &TaskId| spec.steps.iter().find(|step| step.id == *id);
    depth < spec.steps.len()
        && step.when.is_none()
        && matches!(step.depends_on, DependsOn::After(_))
        && step.input_slots().into_iter().all(supplied)
        && step
            .prerequisites()
            .into_iter()
            .all(|id| named(id).is_some_and(|step| certain(spec, input, step, depth + 1)))
}

/// The least the invocations of `step` record: a start and a settlement each,
/// in one batch. `None` when even its smallest fact does not encode.
fn least(step: &Step) -> Option<Extent> {
    let count = match &step.foreach {
        None => 1,
        Some(foreach) => foreach.count.unwrap_or(0),
    };
    let began = Extent::encoded(&Fact::Began {
        sequence: 0,
        producer: Cow::Owned(Producer::plain(&step.id, 1)),
    })
    .ok()?;
    Some(Extent {
        bytes: began.saturating_mul(count.into()),
        facts: 2 * u64::from(count),
    })
}

#[cfg(test)]
mod tests;
