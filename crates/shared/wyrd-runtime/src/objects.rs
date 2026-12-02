//! The object inventory staging seam.
//!
//! The shared storage recorder reserves outbox capacity before a mutation
//! and stages one [`ObjectFact`] for each confirmed effect. The server backs
//! it with its one Scribe outbox; lower crates hold it as `dyn ObjectStage`
//! so they never name the server's sink, exactly as audit uses
//! [`crate::audit::AuditStage`].

use std::sync::Weak;

use tokio::sync::oneshot;
use wyrd_spec::DataTenantId;
use wyrd_spec::storage::ObjectFact;

use crate::outbox::{Outbox, OutboxFull, OutboxSink, Reservation};

/// One fact staged for the inventory, with the sender its sink fires once
/// the fact is durably accepted.
#[derive(Debug)]
pub struct StagedObject {
    /// The confirmed effect.
    pub fact: ObjectFact,
    /// Fired once the sink acknowledges the fact, and only then; a refused
    /// or lost write drops it instead.
    pub acked: oneshot::Sender<()>,
}

/// Non-blocking reservation of inventory capacity ahead of a mutation.
pub trait ObjectStage: Send + Sync {
    /// Reserves `slots` facts of capacity without waiting.
    ///
    /// # Errors
    /// Returns [`OutboxFull`], reserving nothing, when the reserved share is
    /// full; the caller refuses its mutation instead of shedding the fact.
    fn reserve(&self, slots: usize) -> Result<Box<dyn ObjectSlots>, OutboxFull>;
}

/// Capacity reserved by [`ObjectStage::reserve`]; dropping it releases the
/// slots it never spent.
pub trait ObjectSlots: Send + Sync {
    /// Stages `fact` for `tenant` on one reserved slot without waiting and
    /// returns the receiver its acknowledgement fires.
    fn stage(&self, tenant: DataTenantId, fact: ObjectFact) -> oneshot::Receiver<()>;
}

/// The recorder holds its outbox weakly: the outbox's sink reaches the
/// storage that owns the recorder, so a strong hold would keep that storage
/// alive past shutdown.
impl<S> ObjectStage for Weak<Outbox<S>>
where
    S: OutboxSink,
    S::Item: From<StagedObject>,
{
    /// Reserves through the outbox's ordinary non-blocking
    /// [`Outbox::reserve`].
    ///
    /// # Errors
    /// Returns [`OutboxFull`] when the reserved share is full, and with a
    /// zero limit once the outbox is gone, so a mutation after shutdown is
    /// refused rather than left unrecorded.
    fn reserve(&self, slots: usize) -> Result<Box<dyn ObjectSlots>, OutboxFull> {
        let outbox = self.upgrade().ok_or(OutboxFull {
            outbox: S::NAME,
            admitted: 0,
            limit: 0,
            unit: "items",
        })?;
        Ok(Box::new(Outbox::reserve(&outbox, slots)?))
    }
}

impl<S> ObjectSlots for Reservation<S>
where
    S: OutboxSink,
    S::Item: From<StagedObject>,
{
    /// Stages through [`Reservation::stage`].
    fn stage(&self, tenant: DataTenantId, fact: ObjectFact) -> oneshot::Receiver<()> {
        let (acked, receiver) = oneshot::channel();
        Self::stage(self, tenant, StagedObject { fact, acked });
        receiver
    }
}
