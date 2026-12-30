//! Validation of selected histories out of what storage returned.
//!
//! [`HistoryReader`] starts at the pointer each claim supplies and follows
//! predecessors to the admitted input, so an acknowledged sibling is never
//! followed however visible it is. Only [`HistoryReader::finish`], which a
//! caller reaches after its read completed, folds a chain into a state;
//! dropping the reader discards a partial read and returns its memory.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use wyrd_runtime::resources::{ByteCharge, ByteLedger, LedgerRefusal};
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::verification::state::ExecutionState;

use crate::chain::{FRAME_BYTES, frame_count};
use crate::lifecycle::{JudgedFact, LastFact};
use crate::{
    Admission, Chain, End, Extent, Footprint, Frame, HISTORY_FORMAT, Header, HeldFrame, HistoryKey,
    Judged, Pointer, Won, fact,
};

/// Why a selected history cannot be used. None of them permits an older
/// revision or fresh state in its place.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HistoryError {
    /// A selected revision, or a part of it, was not returned.
    #[error("selected revision {revision} is not fully visible")]
    Missing {
        /// The incomplete revision.
        revision: i64,
    },
    /// A selected revision is in a format this release does not read.
    #[error("selected revision {revision} is in history format {found}")]
    Incompatible {
        /// The unreadable revision.
        revision: i64,
        /// Its format.
        found: u32,
    },
    /// The process has no memory for the history now.
    #[error("the selected history does not fit now: {0}")]
    Pressure(#[from] LedgerRefusal),
    /// The stored bytes contradict the selection.
    #[error("selected revision {revision} is corrupt: {reason}")]
    Corrupt {
        /// The contradicting revision.
        revision: i64,
        /// What contradicts it.
        reason: String,
    },
}

/// One validated history, folded once.
#[derive(Debug)]
pub struct History {
    /// Its selected end.
    pub chain: Chain,
    /// The pinned input of revision zero.
    pub admission: Admission,
    /// The state its facts make.
    pub state: ExecutionState,
    /// Whether it ends in a wait; see [`End::parked`].
    pub parked: bool,
    /// The most [`Self::admission`] and [`Self::state`] occupy, charged while
    /// they are held.
    pub memory: ByteCharge,
}

impl History {
    /// What the whole history says about its execution, as [`EndReader`]
    /// reads it from the selected revision alone.
    #[must_use]
    pub fn end(&self) -> End {
        End {
            input: self.chain.input,
            selected: self.state.terminal.as_ref().map(|selected| Won {
                result_id: selected.result_id,
                verdict: selected.outcome.verdict,
                started_at: selected.started_at,
                ended_at: selected.ended_at,
            }),
            parked: self.parked,
        }
    }
}

/// What a part costs beside its bytes until its revision is joined: at most
/// one leaf of the map that holds it, which has eleven entries and its links.
const PART: u64 = 12 * size_of::<(u32, Vec<u8>)>() as u64;

/// Why a history past its limits is corrupt.
const TOO_LARGE: &str = "its chain exceeds a history's limits";

/// One selected revision, verified.
struct Verified {
    /// Its fields.
    header: Header,
    /// Its whole payload.
    payload: Vec<u8>,
}

/// The parts of the selected revision still being read.
struct Assembly {
    /// The fields and frame count every part must repeat; set by the first.
    shape: Option<(Header, u32)>,
    /// The parts received, by ordinal.
    parts: BTreeMap<u32, Vec<u8>>,
}

/// One execution's selected chain, read from its end.
struct ChainReader {
    /// The execution.
    key: HistoryKey,
    /// The revision the parts must belong to next; `None` once revision zero
    /// is verified.
    wanted: Option<Pointer>,
    /// That revision's parts.
    assembly: Assembly,
    /// The verified revisions, newest first.
    verified: Vec<Verified>,
    /// Every byte this chain retains, its directory included.
    memory: ByteCharge,
    /// What the retained parts take of the history's allowance.
    extent: Extent,
}

impl ChainReader {
    /// A reader of the history of `key` that `selected` ends, charging
    /// `ledger`.
    fn new(ledger: &ByteLedger, key: HistoryKey, selected: Pointer) -> Self {
        Self {
            key,
            wanted: Some(selected),
            assembly: Assembly {
                shape: None,
                parts: BTreeMap::new(),
            },
            verified: Vec::new(),
            memory: ledger.empty_charge(),
            extent: Extent::default(),
        }
    }

    /// The verified revision `pointer` names. Verified revisions descend
    /// without a gap, so its place follows from its number.
    fn verified(&self, pointer: Pointer) -> Option<&Verified> {
        let newest = self.verified.first()?.header.pointer.revision;
        let place = usize::try_from(newest.checked_sub(pointer.revision)?).ok()?;
        self.verified
            .get(place)
            .filter(|held| held.header.pointer == pointer)
    }

    /// Take `frame` when it belongs to the selected chain and drop it when it
    /// does not. Its buffer is charged as long as it is here, by `held` and by
    /// this chain for what `held` lacks.
    ///
    /// # Errors
    /// Returns why the chain cannot be used.
    ///
    /// # Panics
    /// Panics when `held` is charged to another ledger than the chain.
    fn push(&mut self, frame: Frame<'_>, held: ByteCharge) -> Result<(), HistoryError> {
        let allocated = match &frame.bytes {
            Cow::Borrowed(bytes) => bytes.len(),
            Cow::Owned(bytes) => bytes.capacity(),
        } as u64;
        self.memory
            .try_grow(allocated.saturating_sub(held.bytes()))?;
        let allocated = allocated.max(held.bytes());
        self.memory.merge(held);
        let (header, frames) = (frame.header, frame.frames);
        if !self.retain(frame)? {
            self.memory.shrink(allocated);
        } else if u32::try_from(self.assembly.parts.len()) == Ok(frames) {
            self.verify(header)?;
        }
        Ok(())
    }

    /// Hold `frame` as a part of the revision being read and return whether
    /// it was: a copy, a sibling and anything older are not.
    ///
    /// # Errors
    /// Returns why the chain cannot be used.
    fn retain(&mut self, frame: Frame<'_>) -> Result<bool, HistoryError> {
        let pointer = frame.header.pointer;
        if let Some(held) = self.verified(pointer) {
            return repeated(held, &frame).map(|()| false);
        }
        if self.wanted != Some(pointer) {
            return Ok(false);
        }
        let revision = pointer.revision;
        if frame.header.format != HISTORY_FORMAT {
            return Err(HistoryError::Incompatible {
                revision,
                found: frame.header.format,
            });
        }
        let shape = (frame.header, frame.frames);
        if *self.assembly.shape.get_or_insert(shape) != shape {
            return Err(corrupt(revision, "its frames disagree"));
        }
        if frame.ordinal >= frame.frames {
            return Err(corrupt(revision, "a frame is out of range"));
        }
        let length = frame.bytes.len();
        let canonical = if frame.ordinal + 1 < frame.frames {
            length == FRAME_BYTES
        } else {
            length <= FRAME_BYTES && (length > 0 || frame.frames == 1)
        };
        if !canonical {
            return Err(corrupt(revision, "a frame has another length"));
        }
        if let Some(held) = self.assembly.parts.get(&frame.ordinal) {
            return if held[..] == frame.bytes[..] {
                Ok(false)
            } else {
                Err(corrupt(revision, "two copies of a frame differ"))
            };
        }
        self.extent = self.extent.plus(Extent::frame(length));
        if self.assembly.parts.is_empty() {
            self.extent.facts += u64::from(frame.header.facts);
        }
        if !self.extent.fits(Extent::LIMIT) {
            return Err(corrupt(revision, TOO_LARGE));
        }
        self.memory.try_grow(PART)?;
        self.assembly
            .parts
            .insert(frame.ordinal, frame.bytes.into_owned());
        Ok(true)
    }

    /// Join the complete parts of `header`'s revision, check them against its
    /// digest and move on to its predecessor.
    ///
    /// # Errors
    /// Returns [`HistoryError::Corrupt`] when they do not have that digest or
    /// place, and [`HistoryError::Pressure`] when joining them does not fit.
    fn verify(&mut self, header: Header) -> Result<(), HistoryError> {
        let revision = header.pointer.revision;
        let mut parts = std::mem::take(&mut self.assembly.parts);
        let directory = parts.len() as u64 * PART;
        self.assembly.shape = None;
        let payload = if parts.len() == 1 {
            parts.pop_first().map(|(_, only)| only).unwrap_or_default()
        } else {
            let length = parts.values().map(Vec::len).sum::<usize>();
            self.memory.try_grow(length as u64)?;
            let mut joined = Vec::with_capacity(length);
            while let Some((_, part)) = parts.pop_first() {
                joined.extend_from_slice(&part);
                self.memory.shrink(part.capacity() as u64);
            }
            joined
        };
        self.memory.shrink(directory);
        if header.digest(&payload) != header.pointer.digest {
            return Err(corrupt(revision, "its content has another digest"));
        }
        let input = self
            .verified
            .last()
            .and_then(|held| held.header.parent)
            .map(|parent| parent.input);
        self.wanted = match header.parent {
            None if revision == 0 => {
                if input.is_some_and(|input| input != header.pointer.digest) {
                    return Err(corrupt(revision, "it is not the input the chain names"));
                }
                None
            }
            Some(parent) if revision > 0 => {
                if input.is_some_and(|input| input != parent.input) {
                    return Err(corrupt(revision, "the chain names two inputs"));
                }
                Some(Pointer {
                    revision: revision - 1,
                    digest: parent.predecessor,
                })
            }
            _ => return Err(corrupt(revision, "only revision zero is an input")),
        };
        self.hold(Verified { header, payload })
    }

    /// Keep `revision`, growing the directory of them under its charge: the
    /// old and the new allocation exist together while it moves.
    ///
    /// # Errors
    /// Returns [`HistoryError::Pressure`] when a larger directory does not
    /// fit.
    fn hold(&mut self, revision: Verified) -> Result<(), HistoryError> {
        let held = self.verified.capacity();
        if self.verified.len() == held {
            self.memory.try_grow(directory(held.max(2) * 2))?;
            self.verified.reserve_exact(held.max(2) * 2 - held);
            self.memory.shrink(directory(held));
        }
        self.verified.push(revision);
        Ok(())
    }

    /// Fold the complete chain forward once.
    ///
    /// What every fact occupies decoded is charged before the first is, and
    /// the largest twice, for the buffers it is decoded through. Only the
    /// former stays charged, for the state that holds it.
    ///
    /// # Errors
    /// Returns [`HistoryError::Missing`] when the input was not reached,
    /// [`HistoryError::Pressure`] when decoding does not fit, and
    /// [`HistoryError::Corrupt`] when a verified fact cannot be folded or
    /// anything but the terminal decision is past [`Extent::ORDINARY`].
    fn finish(mut self) -> Result<History, HistoryError> {
        if let Some(wanted) = self.wanted {
            return Err(HistoryError::Missing {
                revision: wanted.revision,
            });
        }
        let missing = HistoryError::Missing { revision: 0 };
        let newest = self.verified.first().ok_or(missing.clone())?;
        let selected = newest.header.pointer;
        let parked = newest.end()?.parked;
        let root = self.verified.pop().ok_or(missing)?;
        let refused = |header: &Header, reason: String| HistoryError::Corrupt {
            revision: header.pointer.revision,
            reason,
        };
        let (mut decoded, mut largest) = (0, 0);
        for held in self.verified.iter().chain([&root]) {
            fact::items(&held.payload, held.header.facts, |item| {
                let item = Footprint::decoded(item);
                decoded += item;
                largest = largest.max(item);
                Ok(())
            })
            .map_err(|reason| refused(&held.header, reason))?;
        }
        self.memory.try_grow(decoded + largest)?;
        let admission = fact::admission(&root.payload, root.header.facts)
            .map_err(|reason| refused(&root.header, reason))?;
        drop(root.payload);
        let mut state = admission.state();
        let mut ordinary = self.extent;
        while let Some(Verified { header, payload }) = self.verified.pop() {
            let last = fact::fold(&mut state, &payload, header.facts)
                .map_err(|reason| refused(&header, reason))?;
            if state.terminal.is_some() || state.failure.is_some() {
                if !self.verified.is_empty() {
                    return Err(corrupt(selected.revision, "it follows a terminal decision"));
                }
                ordinary = ordinary
                    .less(Extent::revision(payload.len(), header.facts))
                    .plus(match header.facts - 1 {
                        0 => Extent::default(),
                        facts => Extent::revision(payload.len() - 8 - last, facts),
                    });
            }
        }
        if !ordinary.fits(Extent::ORDINARY) {
            return Err(corrupt(selected.revision, TOO_LARGE));
        }
        let identity = Footprint::of(&state.identity).map_or(0, |identity| identity.decoded);
        self.memory
            .shrink(self.memory.bytes().saturating_sub(decoded + identity));
        Ok(History {
            chain: Chain {
                key: self.key,
                input: root.header.pointer.digest,
                selected,
                extent: self.extent,
                closed: state.terminal.is_some() || state.failure.is_some(),
            },
            admission,
            state,
            parked,
            memory: self.memory,
        })
    }
}

/// The bytes a directory of `capacity` verified revisions is allocated.
const fn directory(capacity: usize) -> u64 {
    (capacity * size_of::<Verified>()) as u64
}

/// Check that `frame` repeats what the verified `held` was read from.
///
/// # Errors
/// Returns [`HistoryError::Corrupt`] when it differs.
fn repeated(held: &Verified, frame: &Frame<'_>) -> Result<(), HistoryError> {
    let start = frame.ordinal as usize * FRAME_BYTES;
    let end = held.payload.len().min(start.saturating_add(FRAME_BYTES));
    if frame.header == held.header
        && Some(frame.frames) == frame_count(held.payload.len())
        && frame.ordinal < frame.frames
        && held.payload.get(start..end) == Some(&frame.bytes[..])
    {
        Ok(())
    } else {
        Err(corrupt(
            held.header.pointer.revision,
            "two copies of a frame differ",
        ))
    }
}

/// `revision` contradicting its selection because of `reason`.
fn corrupt(revision: i64, reason: &str) -> HistoryError {
    HistoryError::Corrupt {
        revision,
        reason: reason.to_owned(),
    }
}

impl Verified {
    /// The encoded last fact of this revision; `None` when it holds none.
    ///
    /// # Errors
    /// Returns [`HistoryError::Corrupt`] when its facts cannot be told apart.
    fn last(&self) -> Result<Option<&[u8]>, HistoryError> {
        let mut last = None;
        fact::items(&self.payload, self.header.facts, |item| {
            last = Some(item);
            Ok(())
        })
        .map_err(|reason| corrupt(self.header.pointer.revision, &reason))?;
        Ok(last)
    }

    /// What this revision says about its execution.
    ///
    /// # Errors
    /// Returns [`HistoryError::Corrupt`] when its last fact does not decode.
    fn end(&self) -> Result<End, HistoryError> {
        let Some(parent) = self.header.parent else {
            return Ok(End::admitted(self.header.pointer.digest));
        };
        // A fact other than a selection has no such member, and one without
        // members is not a fact.
        let last = self
            .last()?
            .map(serde_json::from_slice::<LastFact>)
            .transpose()
            .map_err(|error| corrupt(self.header.pointer.revision, &error.to_string()))?;
        Ok(End {
            input: parent.input,
            parked: last.as_ref().is_some_and(LastFact::parks),
            selected: last.and_then(LastFact::won),
        })
    }

    /// What the outcome this revision selects judged, charged to the ledger of
    /// `memory` before it is decoded.
    ///
    /// # Errors
    /// Returns [`HistoryError::Pressure`] when it does not fit and
    /// [`HistoryError::Corrupt`] when the revision does not end in an outcome.
    fn judged(&self, mut memory: ByteCharge) -> Result<Judged, HistoryError> {
        let refused = |reason: &str| corrupt(self.header.pointer.revision, reason);
        let none = || refused("it does not end in an outcome");
        let last = self.last()?.ok_or_else(none)?;
        memory.try_grow(Footprint::decoded(last))?;
        let fact: JudgedFact =
            serde_json::from_slice(last).map_err(|error| refused(&error.to_string()))?;
        fact.judged(memory).ok_or_else(none)
    }
}

/// The selected revisions of many executions, each verified alone and read as
/// a `T`.
///
/// It proves that a revision is the selected one and says how it ends; it
/// does not prove that the revisions before it are readable. Each payload is
/// released as soon as its revision is verified, so a page holds at most the
/// revisions still arriving.
pub struct EndReader<T = End> {
    /// Each execution's selected revision, by execution.
    ends: HashMap<ExecutionId, Ending<T>>,
    /// Reads a verified revision, charging what it keeps to the given charge.
    decode: fn(&Verified, ByteCharge) -> Result<T, HistoryError>,
    /// The allocations of [`Self::ends`] and of the answers made from it.
    memory: ByteCharge,
}

/// What each execution's revision was read as, or why it cannot be used.
///
/// The map stays charged for as long as it exists, so it is only lent out.
/// What an answer itself keeps is charged by the answer.
pub struct Ends<T = End> {
    /// Each answer by its execution.
    read: HashMap<ExecutionId, Result<T, HistoryError>>,
    /// Charged for the allocation of [`Self::read`], and dropped after it.
    _memory: ByteCharge,
}

impl<T> Ends<T> {
    /// What the revision of `execution` was read as; `None` when it was not
    /// selected.
    #[must_use]
    pub fn get(&self, execution: ExecutionId) -> Option<&Result<T, HistoryError>> {
        self.read.get(&execution)
    }

    /// Take every answer out, leaving the map charged.
    pub fn drain(&mut self) -> impl Iterator<Item = (ExecutionId, Result<T, HistoryError>)> + '_ {
        self.read.drain()
    }
}

/// One execution of an [`EndReader`].
enum Ending<T> {
    /// Its selected revision is still being read.
    Reading(Box<ChainReader>),
    /// It was read, or cannot be used.
    Read(Result<T, HistoryError>),
}

impl EndReader {
    /// A reader of how the revision each of `selected` names ends, charged to
    /// `ledger` from the directory of them on.
    ///
    /// # Errors
    /// Returns [`HistoryError::Pressure`] when that directory does not fit,
    /// before it is allocated.
    pub fn new(
        ledger: &ByteLedger,
        selected: &[(HistoryKey, Pointer)],
    ) -> Result<Self, HistoryError> {
        Self::of(ledger, selected, |revision, _| revision.end())
    }
}

impl EndReader<Judged> {
    /// A reader of what the outcome each of `selected` names judged, charged
    /// to `ledger` from the directory of them on.
    ///
    /// # Errors
    /// As [`EndReader::new`].
    pub fn judged(
        ledger: &ByteLedger,
        selected: &[(HistoryKey, Pointer)],
    ) -> Result<Self, HistoryError> {
        Self::of(ledger, selected, Verified::judged)
    }
}

impl<T> EndReader<T> {
    /// What the map of the answers for `count` executions allocates.
    const fn answers(count: usize) -> u64 {
        Footprint::directory::<(ExecutionId, Result<T, HistoryError>)>(count)
    }

    /// A reader of the revision each of `selected` names, charged to `ledger`
    /// and read by `decode`.
    ///
    /// # Errors
    /// As [`EndReader::new`].
    fn of(
        ledger: &ByteLedger,
        selected: &[(HistoryKey, Pointer)],
        decode: fn(&Verified, ByteCharge) -> Result<T, HistoryError>,
    ) -> Result<Self, HistoryError> {
        let count = selected.len();
        let directory = Footprint::directory::<(ExecutionId, Ending<T>)>(count)
            + (count * size_of::<ChainReader>()) as u64;
        let memory = ledger.try_charge(directory + Self::answers(count))?;
        let ends = selected
            .iter()
            .map(|&(key, pointer)| {
                let chain = ChainReader::new(ledger, key, pointer);
                (key.execution, Ending::Reading(Box::new(chain)))
            })
            .collect();
        Ok(Self {
            ends,
            decode,
            memory,
        })
    }

    /// Take `held` when it belongs to a revision still being read and drop
    /// it otherwise. A revision it makes unusable leaves the others as they
    /// were.
    ///
    /// # Panics
    /// Panics when it is charged to another ledger than this reader.
    pub fn take(&mut self, held: HeldFrame) {
        let HeldFrame { frame, memory } = held;
        let Some(slot) = self.ends.get_mut(&frame.header.key.execution) else {
            return;
        };
        let Ending::Reading(chain) = slot else {
            return;
        };
        if chain.key != frame.header.key {
            return;
        }
        let read = match chain.push(frame, memory) {
            Ok(()) => {
                let kept = chain.memory.sibling();
                let revision = chain.verified.first();
                revision.map(|revision| (self.decode)(revision, kept))
            }
            Err(error) => Some(Err(error)),
        };
        if let Some(read) = read {
            *slot = Ending::Read(read);
        }
    }

    /// What each execution's revision was read as once the read ended
    /// successfully, or its own [`HistoryError`]: [`HistoryError::Missing`]
    /// when its selected revision was not fully returned.
    #[must_use]
    pub fn finish(self) -> Ends<T> {
        let mut memory = self.memory;
        let kept = Self::answers(self.ends.len());
        let read = self
            .ends
            .into_iter()
            .map(|(execution, ending)| {
                let read = match ending {
                    Ending::Read(read) => read,
                    Ending::Reading(chain) => Err(HistoryError::Missing {
                        revision: chain.wanted.map_or(0, |wanted| wanted.revision),
                    }),
                };
                (execution, read)
            })
            .collect();
        memory.shrink(memory.bytes().saturating_sub(kept));
        Ends {
            read,
            _memory: memory,
        }
    }
}

/// The selected chains of one read, each validated on its own.
///
/// The read must return an execution's frames by descending revision; within
/// one revision they may come in any order and any number of times. Siblings
/// and other executions' frames are dropped as they come.
pub struct HistoryReader {
    /// Each chain, or why it cannot be used.
    chains: Vec<Slot>,
    /// The allocation of [`Self::chains`], charged while it is held.
    memory: ByteCharge,
}

/// One execution of a [`HistoryReader`].
type Slot = (HistoryKey, Result<ChainReader, HistoryError>);

impl HistoryReader {
    /// A reader of the history each of `selected` ends, charged to `ledger`
    /// from the directory of them on.
    ///
    /// # Errors
    /// Returns [`HistoryError::Pressure`] when that directory does not fit,
    /// before it is allocated.
    pub fn new(
        ledger: &ByteLedger,
        selected: &[(HistoryKey, Pointer)],
    ) -> Result<Self, HistoryError> {
        let memory = ledger.try_charge(size_of::<Slot>() as u64 * selected.len() as u64)?;
        let chains = selected
            .iter()
            .map(|&(key, pointer)| (key, Ok(ChainReader::new(ledger, key, pointer))))
            .collect();
        Ok(Self { chains, memory })
    }

    /// Take the next `frame` of the read, which nothing charged yet. A chain
    /// it makes unusable releases what it held and leaves every other chain as
    /// it was.
    pub fn push(&mut self, frame: Frame<'_>) {
        self.offer(frame, self.memory.sibling());
    }

    /// Take `held` as [`Self::push`] takes a frame, its charge passing to the
    /// chain that keeps it.
    ///
    /// # Panics
    /// Panics when it is charged to another ledger than this reader.
    pub fn take(&mut self, held: HeldFrame) {
        let HeldFrame { frame, memory } = held;
        self.offer(frame, memory);
    }

    /// Offer `frame`, which `held` charges, to the chain of its execution.
    ///
    /// # Panics
    /// Panics when `held` is charged to another ledger than this reader.
    fn offer(&mut self, frame: Frame<'_>, held: ByteCharge) {
        let owner = self
            .chains
            .iter_mut()
            .find(|(key, _)| *key == frame.header.key);
        if let Some((_, slot)) = owner
            && let Ok(chain) = slot
            && let Err(error) = chain.push(frame, held)
        {
            *slot = Err(error);
        }
    }

    /// Fold every complete chain, once the read ended successfully.
    ///
    /// Each execution has its own [`HistoryError`] when its chain cannot be
    /// used. They come in the order they were selected, each folded when it is
    /// taken, so no second directory holds the results; this one stays charged
    /// until the iterator is dropped.
    pub fn finish(self) -> impl Iterator<Item = (HistoryKey, Result<History, HistoryError>)> {
        let Self { chains, memory } = self;
        chains.into_iter().map(move |(key, chain)| {
            // Owned here, so it is returned after the directory it pays for.
            let _directory = &memory;
            (key, chain.and_then(ChainReader::finish))
        })
    }
}

#[cfg(test)]
mod tests;
