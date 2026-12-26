//! Validation of selected histories out of what storage returned.
//!
//! [`HistoryReader`] starts at the pointer each claim supplies and follows
//! predecessors to the admitted input, so an acknowledged sibling is never
//! followed however visible it is. Only [`HistoryReader::finish`], which a
//! caller reaches after its read completed, folds a chain into a state;
//! dropping the reader discards a partial read and returns its memory.

use std::collections::BTreeMap;

use wyrd_runtime::resources::{ByteCharge, ByteLedger, LedgerRefusal};
use wyrd_spec::verification::state::ExecutionState;

use crate::chain::{FRAME_BYTES, frame_count};
use crate::{Admission, Chain, Frame, HISTORY_FORMAT, Header, HistoryKey, Pointer, fact};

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
    /// The bytes of the facts the state was decoded from, charged while the
    /// state is held.
    pub memory: ByteCharge,
}

/// What a retained part costs beside its bytes: its entry here and, once
/// verified, its revision's.
const ENTRY: u64 = (size_of::<(u32, Vec<u8>)>() + size_of::<Verified>()) as u64;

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
    /// The part of [`Self::memory`] that only the reader's own maps need.
    directory: u64,
}

impl ChainReader {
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
    /// does not.
    ///
    /// # Errors
    /// Returns why the chain cannot be used.
    fn push(&mut self, frame: Frame<'_>) -> Result<(), HistoryError> {
        let pointer = frame.header.pointer;
        if let Some(held) = self.verified(pointer) {
            return repeated(held, &frame);
        }
        if self.wanted != Some(pointer) {
            return Ok(());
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
                Ok(())
            } else {
                Err(corrupt(revision, "two copies of a frame differ"))
            };
        }
        self.memory.try_grow(frame.bytes.len() as u64 + ENTRY)?;
        self.directory += ENTRY;
        self.assembly
            .parts
            .insert(frame.ordinal, frame.bytes.into_owned());
        if u32::try_from(self.assembly.parts.len()) == Ok(frame.frames) {
            self.verify(frame.header)?;
        }
        Ok(())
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
        self.assembly.shape = None;
        let payload = if parts.len() == 1 {
            parts.pop_first().map(|(_, only)| only).unwrap_or_default()
        } else {
            let length = parts.values().map(Vec::len).sum::<usize>();
            self.memory.try_grow(length as u64)?;
            let mut joined = Vec::with_capacity(length);
            while let Some((_, part)) = parts.pop_first() {
                joined.extend_from_slice(&part);
                self.memory.shrink(part.len() as u64);
            }
            joined
        };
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
        self.verified.push(Verified { header, payload });
        Ok(())
    }

    /// Fold the complete chain forward once.
    ///
    /// Each payload is released as it is decoded; its charge stays for the
    /// state that replaces it.
    ///
    /// # Errors
    /// Returns [`HistoryError::Missing`] when the input was not reached,
    /// [`HistoryError::Pressure`] when decoding does not fit, and
    /// [`HistoryError::Corrupt`] when a verified fact cannot be folded.
    fn finish(mut self) -> Result<History, HistoryError> {
        if let Some(wanted) = self.wanted {
            return Err(HistoryError::Missing {
                revision: wanted.revision,
            });
        }
        let missing = HistoryError::Missing { revision: 0 };
        let selected = self.verified.first().ok_or(missing.clone())?.header.pointer;
        let root = self.verified.pop().ok_or(missing)?;
        let refused = |header: &Header, reason: String| HistoryError::Corrupt {
            revision: header.pointer.revision,
            reason,
        };
        let largest = self.verified.iter().map(|held| held.payload.len()).max();
        let decoding = largest.unwrap_or(0).max(root.payload.len()) as u64;
        self.memory.try_grow(decoding)?;
        let admission = fact::admission(&root.payload, root.header.facts)
            .map_err(|reason| refused(&root.header, reason))?;
        let mut state = admission.state();
        while let Some(Verified { header, payload }) = self.verified.pop() {
            fact::fold(&mut state, &payload, header.facts)
                .map_err(|reason| refused(&header, reason))?;
        }
        self.memory.shrink(decoding + self.directory);
        Ok(History {
            chain: Chain {
                key: self.key,
                input: root.header.pointer.digest,
                selected,
            },
            admission,
            state,
            memory: self.memory,
        })
    }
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

/// The selected chains of one read, each validated on its own.
///
/// The read must return an execution's frames by descending revision; within
/// one revision they may come in any order and any number of times. Siblings
/// and other executions' frames are dropped as they come.
pub struct HistoryReader {
    /// Each chain, or why it cannot be used.
    chains: Vec<(HistoryKey, Result<ChainReader, HistoryError>)>,
}

impl HistoryReader {
    /// A reader of the history each of `selected` ends, charged to `ledger`.
    #[must_use]
    pub fn new(
        ledger: &ByteLedger,
        selected: impl IntoIterator<Item = (HistoryKey, Pointer)>,
    ) -> Self {
        let chains = selected
            .into_iter()
            .map(|(key, pointer)| {
                let chain = ChainReader {
                    key,
                    wanted: Some(pointer),
                    assembly: Assembly {
                        shape: None,
                        parts: BTreeMap::new(),
                    },
                    verified: Vec::new(),
                    memory: ledger.empty_charge(),
                    directory: 0,
                };
                (key, Ok(chain))
            })
            .collect();
        Self { chains }
    }

    /// Take the next `frame` of the read. A chain it makes unusable releases
    /// what it held and leaves every other chain as it was.
    pub fn push(&mut self, frame: Frame<'_>) {
        let owner = self
            .chains
            .iter_mut()
            .find(|(key, _)| *key == frame.header.key);
        if let Some((_, slot)) = owner
            && let Ok(chain) = slot
            && let Err(error) = chain.push(frame)
        {
            *slot = Err(error);
        }
    }

    /// Fold every complete chain, once the read ended successfully.
    ///
    /// Each execution has its own [`HistoryError`] when its chain cannot be
    /// used.
    #[must_use]
    pub fn finish(self) -> Vec<(HistoryKey, Result<History, HistoryError>)> {
        self.chains
            .into_iter()
            .map(|(key, chain)| (key, chain.and_then(ChainReader::finish)))
            .collect()
    }
}

#[cfg(test)]
mod tests;
