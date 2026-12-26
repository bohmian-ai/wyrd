//! What one execution's history holds, owes and has promised, within its
//! limits.
//!
//! [`HistoryAccount`] counts bytes and facts from the first moment they are
//! owed: room reserved for a running effect, facts captured but not frozen,
//! and everything frozen or selected. Bytes and facts are limited
//! independently. The settlements an outcome repeats, and the evidence only it
//! holds, are owed until the terminal decision, and the last
//! [`Extent::CLOSURE`] is never given to anything else, so an execution can
//! always record how it ended.
//!
//! An attempt records only what its room was kept for: a fact its room has
//! none left for is refused, never taken from capacity nothing reserved.

use std::borrow::Cow;
use std::collections::BTreeMap;

use vala_verify_agent::session_belongs;
use vala_verify_eval::Growth;
use vala_verify_history::{Extent, Fact, Facts, Footprint};
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::execution::{InputDeclaration, InvocationSettlement, Producer};
use wyrd_spec::verification::state::{ExecutionState, RecordedApproval};

pub(crate) use plan::possible;

mod plan;

/// What an outcome repeats of one step or requirement that never settled,
/// beside its own declaration: its field names, status and reason.
const UNSETTLED_BYTES: u64 = 512;

/// The most one growth takes, as reserved for it.
pub struct Need {
    /// What it records; `None` when nothing guarantees a maximum.
    records: Option<Extent>,
    /// The longest settlement among them, which the outcome repeats.
    settlement: u64,
    /// Session turns and publications among them.
    turns: u32,
    /// The longest of those.
    turn_bytes: u64,
    /// Evidence only the outcome holds.
    evidence: u64,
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
                producer: Some((*producer).clone()),
                ..Self::only(began(producer)?)
            },
            Growth::Settlement(producer, settlement) => {
                let encoded = settled(settlement)?;
                Self {
                    settlement: encoded,
                    producer: Some((*producer).clone()),
                    ..Self::only(Extent::fact(encoded))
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
                    settlement: encoded,
                    turns: bound.map_or(0, |bound| bound.records),
                    turn_bytes: bound.map_or(0, |bound| bound.record_bytes),
                    evidence: bound.map_or(0, |bound| bound.evidence_bytes),
                    producer: Some((*producer).clone()),
                }
            }
            Growth::Control(control) => {
                Self::only(Extent::of(&Fact::Control(Cow::Borrowed(control)))?)
            }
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
                Self::only(records)
            }
        })
    }

    /// A growth of exactly `records` that no attempt makes.
    const fn only(records: Extent) -> Self {
        Self {
            records: Some(records),
            settlement: 0,
            turns: 0,
            turn_bytes: 0,
            evidence: 0,
            producer: None,
        }
    }

    /// Everything it takes.
    fn total(&self) -> Option<Extent> {
        let outcome = self.settlement.saturating_add(self.evidence);
        self.records.map(|records| records.plus(owed(outcome)))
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
    /// The longest settlement it may record.
    settlement: u64,
    /// Session turns and publications it may still record.
    turns: u32,
    /// The longest of those.
    turn_bytes: u64,
    /// The part of [`Self::left`] for evidence the attempt has yet to report.
    evidence: u64,
    /// The memory of what remains.
    memory: ByteCharge,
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

    /// Whether `fact`, `encoded` bytes long, is within what its kind was
    /// given here.
    fn admits(&self, fact: &Fact<'_>, encoded: u64) -> bool {
        match fact {
            Fact::Settled { .. } => encoded <= self.settlement,
            Fact::Turn { .. } | Fact::Published(_) => self.turns > 0 && encoded <= self.turn_bytes,
            _ => true,
        }
    }

    /// Keep only `left`, giving back the memory of the rest.
    fn keep(&mut self, left: Extent) {
        self.left = left;
        let spent = self.memory.bytes().saturating_sub(left.bytes);
        self.memory.shrink(spent);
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
    /// Bytes of the evidence only the outcome holds.
    evidence: u64,
    /// Rooms still held.
    rooms: Vec<Room>,
    /// The id of the last room.
    last: u64,
    /// Whether something could not be recorded; nothing but a failure is
    /// recorded afterwards.
    exhausted: bool,
    /// Whether the terminal decision is recorded; nothing is afterwards.
    closed: bool,
    /// The memory of what was captured, decoded, beside the pending bytes:
    /// what the live state holds of it, and what the run that made it does.
    live: ByteCharge,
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
            evidence: 0,
            rooms: Vec::new(),
            last: 0,
            exhausted: false,
            closed: state.terminal.is_some() || state.failure.is_some(),
            live: ledger.empty_charge(),
        }
    }

    /// The ledger everything here is charged to.
    pub(crate) const fn ledger(&self) -> &ByteLedger {
        self.live.ledger()
    }

    /// Everything recorded, and what the outcome will hold beside it.
    fn used(&self) -> Extent {
        let outcome = self.settled.saturating_add(self.declared);
        self.recorded
            .plus(self.facts.extent())
            .plus(owed(outcome.saturating_add(self.evidence)))
    }

    /// Everything still promised to rooms.
    fn promised(&self) -> Extent {
        let left = self.rooms.iter().map(|room| room.left);
        left.fold(Extent::default(), Extent::plus)
    }

    /// Owe what the outcome repeats of `spec`.
    pub(crate) fn declare(&mut self, spec: &VerifierSpec) {
        self.declared = declared_bytes(spec);
    }

    /// Owe `evidence`, everything the outcome holds beyond the declared
    /// inputs so far, and return whether it fits: once `producer` returned,
    /// within what it and every other attempt still running were given for
    /// it, and before any ran, beside everything recorded.
    pub(crate) fn evidence(
        &mut self,
        producer: Option<&Producer>,
        evidence: &BTreeMap<SlotName, InputDeclaration>,
    ) -> bool {
        let held = if evidence.is_empty() {
            0
        } else {
            Extent::encoded(evidence).unwrap_or(u64::MAX)
        };
        let given = |sum: u64, room: &Room| sum.saturating_add(room.evidence);
        let fits = if producer.is_some() {
            held <= self.rooms.iter().fold(self.evidence, given)
        } else {
            let before = self.used().less(owed(self.evidence));
            before.plus(owed(held)).fits(Extent::ORDINARY)
        };
        if self.exhausted || !fits {
            self.exhausted = true;
            return false;
        }
        self.evidence = held;
        for room in &mut self.rooms {
            if producer.is_some() && room.producer.as_ref() == producer {
                let reported = std::mem::take(&mut room.evidence);
                room.keep(room.left.less(owed(reported)));
            }
        }
        true
    }

    /// Keep room for `need`, whose attempt is recorded as `sequence` if it
    /// already is.
    pub(crate) fn reserve(&mut self, need: &Need, sequence: Option<i64>) -> Reserved {
        let used = self.used();
        let Some(total) = need
            .total()
            .filter(|total| !self.exhausted && used.plus(*total).fits(Extent::ORDINARY))
        else {
            self.exhausted = true;
            return Reserved::Never;
        };
        if !used
            .plus(self.promised())
            .plus(total)
            .fits(Extent::ORDINARY)
        {
            return Reserved::Later;
        }
        let ledger = self.ledger();
        let Ok(memory) = ledger.try_charge(total.bytes) else {
            let held: u64 = self.rooms.iter().map(|room| room.memory.bytes()).sum();
            let enough = ledger.available().saturating_add(held) >= total.bytes;
            return if enough {
                Reserved::Later
            } else {
                Reserved::Pressure
            };
        };
        self.last += 1;
        self.rooms.push(Room {
            id: self.last,
            producer: need.producer.clone(),
            sequence,
            left: total,
            settlement: need.settlement,
            turns: need.turns,
            turn_bytes: need.turn_bytes,
            evidence: need.evidence,
            memory,
        });
        Reserved::Room(self.last)
    }

    /// Give back what the room `id` did not use. An attempt that started and
    /// never returned may still have added evidence, so all it was given for
    /// that stays owed until what there is is reported next.
    pub(crate) fn release(&mut self, id: u64) {
        if let Some(at) = self.rooms.iter().position(|room| room.id == id) {
            let room = self.rooms.remove(at);
            if room.sequence.is_some() {
                self.evidence = self.evidence.saturating_add(room.evidence);
            }
        }
    }

    /// Whether something could not be recorded.
    pub(crate) const fn exhausted(&self) -> bool {
        self.exhausted
    }

    /// Whether the attempt whose turns `session` holds has room for another.
    /// One that asks for a turn past its last ends the execution, before the
    /// model call that would make it.
    pub(crate) fn admits_turn(&mut self, session: &str) -> bool {
        self.exhausted |= self.rooms.iter().any(|room| {
            let producer = room.producer.as_ref();
            room.turns == 0 && producer.is_some_and(|it| session_belongs(session, it))
        });
        !self.exhausted
    }

    /// Keep `fact` and return whether it was recorded: in the room kept for
    /// it, or beside every room.
    pub(crate) fn capture(&mut self, fact: &Fact<'_>) -> bool {
        if self.exhausted || self.closed {
            return false;
        }
        let own = self.rooms.iter().position(|room| room.keeps(fact));
        let used = self.used().plus(self.promised());
        let room = own.map(|at| &self.rooms[at]);
        let (mut spent, mut repeated, mut decoded) = (Extent::default(), 0, 0);
        let kept = self.facts.capture_if(fact, |added, size| {
            if matches!(fact, Fact::Settled { .. }) {
                repeated = size.encoded;
            }
            decoded = size.decoded;
            spent = added.plus(owed(repeated));
            match room {
                Some(room) => room.admits(fact, size.encoded) && spent.fits(room.left),
                None => used.plus(spent).fits(Extent::ORDINARY),
            }
        });
        self.exhausted = !kept;
        if kept {
            self.settled = self.settled.saturating_add(repeated);
            self.live.grow_infallible(decoded.saturating_mul(2));
            if let Some(room) = own.map(|at| &mut self.rooms[at]) {
                room.keep(room.left.less(spent));
                match fact {
                    Fact::Began { sequence, .. } => room.sequence = Some(*sequence),
                    Fact::Turn { .. } | Fact::Published(_) => room.turns -= 1,
                    _ => {}
                }
            }
        }
        kept
    }

    /// Keep the terminal decision `fact`, which may use what is reserved for
    /// it, and return whether it was recorded.
    pub(crate) fn close(&mut self, fact: &Fact<'_>) -> bool {
        let before = self.recorded.plus(self.facts.extent());
        let mut decoded = 0;
        let kept = !self.closed
            && self.facts.capture_if(fact, |added, size| {
                decoded = size.decoded;
                before.plus(added).fits(Extent::LIMIT)
            });
        if kept {
            self.closed = true;
            self.live.grow_infallible(decoded);
        }
        kept
    }

    /// The captured facts as the next revision, counted as recorded from now
    /// on.
    pub(crate) fn freeze(&mut self) -> Facts {
        self.recorded = self.recorded.plus(self.facts.extent());
        let next = Facts::new(self.live.ledger());
        std::mem::replace(&mut self.facts, next)
    }

    /// The most a decoded copy of `item` occupies. What does not encode is
    /// counted as nothing: its own capture already refused it.
    pub(crate) fn decoded(item: &impl serde::Serialize) -> u64 {
        Footprint::of(item).map_or(0, |size| size.decoded)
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

#[cfg(test)]
mod tests;
