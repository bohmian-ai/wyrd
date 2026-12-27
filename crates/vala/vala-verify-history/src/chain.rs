//! The canonical identity of each revision of an execution's history.
//!
//! A revision is one [`Candidate`]: revision zero holds the admitted input
//! and every later one the facts recorded since its predecessor. Its digest
//! is SHA-256 over length-delimited fields, each its big-endian `u64` byte
//! length and its bytes, in this order:
//!
//! | Field | Bytes |
//! |---|---|
//! | domain | [`INPUT_DOMAIN`] or [`BATCH_DOMAIN`] |
//! | tenant, execution | 16 each |
//! | format | big-endian `u32` |
//! | revision | big-endian `i64`, never negative |
//! | predecessor digest, input digest | 32 each; absent at revision zero |
//! | fact count | big-endian `u32` |
//! | payload | each fact as its own field, in order |
//!
//! A fact's bytes are the JSON its writer produced once. Readers digest the
//! stored bytes and never encode them again, and JSON object members keep
//! the order they were recorded in, which is content an Agent can read.

use std::borrow::Cow;

use chrono::{DateTime, Utc};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::ExecutionId;

use crate::{Admission, Extent, Facts};

/// The history format this release writes and reads.
pub const HISTORY_FORMAT: u32 = 1;

/// The most payload bytes one [`Frame`] carries. Every frame but the last is
/// full, so a payload has one framing.
pub const FRAME_BYTES: usize = 256 * 1024;

/// The digest domain of revision zero.
const INPUT_DOMAIN: &[u8] = b"wyrd.verification.history.input.v1";

/// The digest domain of every later revision.
const BATCH_DOMAIN: &[u8] = b"wyrd.verification.history.batch.v1";

/// The digest domain of a frame's transport identity.
const FRAME_DOMAIN: &[u8] = b"wyrd.verification.history.frame.v1";

/// The execution a history belongs to, and where its frames are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryKey {
    /// Its tenant.
    pub tenant: DataTenantId,
    /// The execution.
    pub execution: ExecutionId,
    /// When it was admitted, fixed before its input is staged. Every frame is
    /// stored under it, so a history stays together whatever day a revision
    /// is written on. It places a history and does not identify its content,
    /// so no digest covers it.
    pub admission_at: DateTime<Utc>,
}

/// One exact revision of a history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pointer {
    /// The revision; zero is the admitted input.
    pub revision: i64,
    /// The full digest of its content.
    pub digest: Sha256Hex,
}

/// What a revision after zero follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parent {
    /// The digest of the revision before it.
    pub predecessor: Sha256Hex,
    /// The digest of revision zero.
    pub input: Sha256Hex,
}

/// The fields a candidate's digest binds beside its payload, which every
/// frame of it repeats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The execution.
    pub key: HistoryKey,
    /// The format, [`HISTORY_FORMAT`] when written.
    pub format: u32,
    /// The revision and the digest claimed for it.
    pub pointer: Pointer,
    /// What it follows; `None` exactly at revision zero.
    pub parent: Option<Parent>,
    /// How many facts the payload holds.
    pub facts: u32,
}

impl Header {
    /// The digest these fields and `payload` have, whatever
    /// [`Self::pointer`] claims.
    pub(crate) fn digest(&self, payload: &[u8]) -> Sha256Hex {
        let domain = if self.parent.is_some() {
            BATCH_DOMAIN
        } else {
            INPUT_DOMAIN
        };
        let mut hash = Sha256::new();
        field(&mut hash, domain);
        field(&mut hash, self.key.tenant.as_uuid().as_bytes());
        field(&mut hash, self.key.execution.as_uuid().as_bytes());
        field(&mut hash, &self.format.to_be_bytes());
        field(&mut hash, &self.pointer.revision.to_be_bytes());
        if let Some(parent) = &self.parent {
            field(&mut hash, parent.predecessor.as_bytes());
            field(&mut hash, parent.input.as_bytes());
        }
        field(&mut hash, &self.facts.to_be_bytes());
        field(&mut hash, payload);
        Sha256Hex::from(<[u8; 32]>::from(hash.finalize()))
    }
}

/// Add `bytes` to `hash` behind their length.
fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

/// One part of a candidate as it is stored: written borrowing the payload,
/// read owning it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame<'a> {
    /// The candidate's fields.
    pub header: Header,
    /// This part's place in the payload, from zero.
    pub ordinal: u32,
    /// How many parts the payload has.
    pub frames: u32,
    /// This part of the payload.
    pub bytes: Cow<'a, [u8]>,
}

/// A frame read from storage with the charge of its bytes, which its taker
/// holds as long as the frame, whatever became of the read it came from.
#[derive(Debug)]
pub struct HeldFrame {
    /// The frame. Declared first, so it is gone before its charge returns.
    pub(crate) frame: Frame<'static>,
    /// What its bytes occupy.
    pub(crate) memory: ByteCharge,
}

impl HeldFrame {
    /// `frame`, whose bytes `memory` was charged for before they were read.
    #[must_use]
    pub const fn new(frame: Frame<'static>, memory: ByteCharge) -> Self {
        Self { frame, memory }
    }
}

impl std::ops::Deref for HeldFrame {
    /// The frame alone, without its charge.
    type Target = Frame<'static>;

    /// The frame, borrowed so that it cannot leave its charge behind.
    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

impl Frame<'_> {
    /// The identity this frame is stored under: the same for every retry of
    /// its candidate, and different for any other candidate or part.
    #[must_use]
    pub fn id(&self) -> Uuid {
        let mut hash = Sha256::new();
        field(&mut hash, FRAME_DOMAIN);
        field(&mut hash, self.header.key.tenant.as_uuid().as_bytes());
        field(&mut hash, self.header.key.execution.as_uuid().as_bytes());
        field(&mut hash, &self.header.pointer.revision.to_be_bytes());
        field(&mut hash, self.header.pointer.digest.as_bytes());
        field(&mut hash, &self.ordinal.to_be_bytes());
        let digest = hash.finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }

    /// This frame owning its bytes.
    #[must_use]
    pub fn into_owned(self) -> Frame<'static> {
        Frame {
            header: self.header,
            ordinal: self.ordinal,
            frames: self.frames,
            bytes: Cow::Owned(self.bytes.into_owned()),
        }
    }
}

/// The frames `length` payload bytes make; an empty payload still has one.
pub(crate) fn frame_count(length: usize) -> Option<u32> {
    u32::try_from(length.div_ceil(FRAME_BYTES).max(1)).ok()
}

/// One frozen revision offered for selection. Recording it proves only that
/// its bytes are kept; the queue decides whether it is ever selected.
#[derive(Debug)]
pub struct Candidate {
    /// Its fields and digest.
    header: Header,
    /// The parts of its payload.
    frames: u32,
    /// Its encoded facts.
    payload: Vec<u8>,
    /// What the history takes with this revision as its end.
    extent: Extent,
    /// Whether it ends in the terminal decision.
    closed: bool,
    /// The payload's allocation, returned when the candidate is dropped.
    _memory: ByteCharge,
}

impl Candidate {
    /// Revision zero of `key`, holding `admission` charged to `ledger`.
    ///
    /// # Errors
    /// Returns [`CandidateError`] when it does not encode or fit a history.
    pub fn input(
        key: HistoryKey,
        admission: &Admission,
        ledger: &ByteLedger,
    ) -> Result<Self, CandidateError> {
        let mut facts = Facts::new(ledger);
        let length = Extent::encoded(admission)?;
        facts.append(
            admission,
            usize::try_from(length).map_err(|_| CandidateError::TooLarge)?,
        );
        Self::new(key, 0, None, facts, Extent::default())
    }

    /// The `facts` as `revision` of `key` behind `parent`, whose history
    /// takes `before`.
    ///
    /// # Errors
    /// Returns [`CandidateError::Encode`] when a fact did not encode, and
    /// [`CandidateError::TooLarge`] past [`Extent::LIMIT`], or when what
    /// precedes a terminal decision is past [`Extent::ORDINARY`].
    pub(crate) fn new(
        key: HistoryKey,
        revision: i64,
        parent: Option<Parent>,
        facts: Facts,
        before: Extent,
    ) -> Result<Self, CandidateError> {
        let (facts, payload, memory, open) = facts.into_parts()?;
        let extent = before.plus(Extent::revision(payload.len(), facts));
        let closed = open.is_some();
        let ordinary = open.map_or(extent, |open| before.plus(open));
        if !ordinary.fits(Extent::ORDINARY) || !extent.fits(Extent::LIMIT) {
            return Err(CandidateError::TooLarge);
        }
        let mut header = Header {
            key,
            format: HISTORY_FORMAT,
            pointer: Pointer {
                revision,
                digest: Sha256Hex::from([0; 32]),
            },
            parent,
            facts,
        };
        header.pointer.digest = header.digest(&payload);
        Ok(Self {
            header,
            frames: frame_count(payload.len()).ok_or(CandidateError::TooLarge)?,
            payload,
            extent,
            closed,
            _memory: memory,
        })
    }

    /// Its revision and digest.
    #[must_use]
    pub const fn pointer(&self) -> Pointer {
        self.header.pointer
    }

    /// The history that ends in this revision, to continue from once the
    /// queue selected it.
    #[must_use]
    pub fn chain(&self) -> Chain {
        let selected = self.header.pointer;
        Chain {
            key: self.header.key,
            input: self
                .header
                .parent
                .map_or(selected.digest, |parent| parent.input),
            selected,
            extent: self.extent,
            closed: self.closed,
        }
    }

    /// Its frames in order, the same for every call.
    pub fn frames(&self) -> impl Iterator<Item = Frame<'_>> {
        (0..self.frames).map(|ordinal| {
            let start = ordinal as usize * FRAME_BYTES;
            let end = self.payload.len().min(start + FRAME_BYTES);
            Frame {
                header: self.header,
                ordinal,
                frames: self.frames,
                bytes: Cow::Borrowed(&self.payload[start..end]),
            }
        })
    }
}

/// Why a revision cannot be offered.
#[derive(Debug, thiserror::Error)]
pub enum CandidateError {
    /// A fact does not encode.
    #[error("a recorded fact does not encode: {0}")]
    Encode(#[from] serde_json::Error),
    /// The payload or the revision exceeds what a history can hold.
    #[error("the revision exceeds what a history can hold")]
    TooLarge,
    /// The history already ended in a terminal decision.
    #[error("nothing follows a terminal decision")]
    Closed,
}

/// The selected end of one execution's history, which the next revision
/// follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chain {
    /// The execution.
    pub(crate) key: HistoryKey,
    /// The digest of revision zero.
    pub(crate) input: Sha256Hex,
    /// The selected revision.
    pub(crate) selected: Pointer,
    /// What every revision up to it takes.
    pub(crate) extent: Extent,
    /// Whether it ends in the terminal decision, which nothing follows.
    pub(crate) closed: bool,
}

impl Chain {
    /// The execution.
    #[must_use]
    pub const fn key(&self) -> HistoryKey {
        self.key
    }

    /// The selected revision.
    #[must_use]
    pub const fn selected(&self) -> Pointer {
        self.selected
    }

    /// What the history takes, the admitted input included.
    #[must_use]
    pub const fn extent(&self) -> Extent {
        self.extent
    }

    /// `facts` as the one revision that can follow the selected one.
    ///
    /// # Errors
    /// Returns [`CandidateError::Closed`] when the selected one holds the
    /// terminal decision, [`CandidateError::Encode`] when a fact did not
    /// encode, and [`CandidateError::TooLarge`] past what a history can hold.
    pub fn next(&self, facts: Facts) -> Result<Candidate, CandidateError> {
        if self.closed {
            return Err(CandidateError::Closed);
        }
        let revision = self
            .selected
            .revision
            .checked_add(1)
            .ok_or(CandidateError::TooLarge)?;
        let parent = Parent {
            predecessor: self.selected.digest,
            input: self.input,
        };
        Candidate::new(self.key, revision, Some(parent), facts, self.extent)
    }
}

#[cfg(test)]
pub(crate) mod tests;
