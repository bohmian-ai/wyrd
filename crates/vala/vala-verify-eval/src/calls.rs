//! Tool-call records, request allowance and host-work settlement of one
//! logical invocation.
//!
//! The graph keeps a [`ToolCallsOwner`] outside every attempt it times and
//! gives each attempt a [`ToolCalls`] handle. Work an invocation left behind
//! moves to the run's [`HostWork`], which the run settles before it records
//! what follows.

use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;
use wyrd_spec::verification::execution::ToolCallRecord;

/// The caller-owned tool-call records, request allowance, and host-work
/// settlement of one logical invocation: a step action across its retries,
/// or one check.
///
/// The engine creates one per invocation, keeps it outside every attempt it
/// times, and hands each attempt only a [`ToolCalls`] handle in
/// [`BlockCall::tool_calls`](crate::BlockCall). After each attempt, even one
/// it timed out and dropped, it awaits [`Self::settle`] so host work the
/// attempt started ends before a retry or result, then reads
/// [`Self::settled`] into the produced result whatever the outcome. It is the
/// only way to await or read that state, so an executor cannot take the
/// cleanup its caller must finish.
///
/// When the owner itself is dropped before settling, as when its run
/// discards a speculative step or reaches its deadline, the host work still
/// owed moves to the [`HostWork`] it was [adopted by](Self::adopted_by), so
/// the run's owner can settle it before it records what follows.
pub struct ToolCallsOwner<R: Send + 'static = ()> {
    /// The state its handles share.
    calls: ToolCalls,
    /// Where settlements still owed go when the owner is dropped; `None`
    /// drops them with it.
    orphans: Option<HostWork>,
    /// What the running attempt may still record; kept until its host work
    /// has ended.
    room: Option<R>,
}

impl<R: Send + 'static> fmt::Debug for ToolCallsOwner<R> {
    /// The calls and whether room is held for them.
    ///
    /// # Errors
    /// Returns the formatter's error when writing to it fails.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolCallsOwner")
            .field("calls", &self.calls)
            .field("room", &self.room.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for ToolCallsOwner {
    /// A fresh invocation: no records, nothing spent, nothing to settle.
    fn default() -> Self {
        Self::resumed(0)
    }
}

impl<R: Send + 'static> Drop for ToolCallsOwner<R> {
    /// Hands every settlement whose host work has not ended, including one
    /// a dropped [`Self::settle`] was awaiting, to the adopting
    /// [`HostWork`], with the room that work may still use.
    fn drop(&mut self) {
        let Some(orphans) = &self.orphans else {
            return;
        };
        let owed = std::mem::take(&mut *self.calls.inner.settlements());
        match self.room.take() {
            Some(room) if !owed.is_empty() => orphans.adopt(async move {
                for owed in &owed {
                    owed.settle().await;
                }
                drop(room);
            }),
            _ => orphans.pending().extend(owed),
        }
    }
}

/// Host work that outlived the invocation that started it.
///
/// One run owns one, shared by its clones: every [`ToolCallsOwner`] the run
/// creates is [adopted](ToolCallsOwner::adopted_by) by it, so an invocation
/// dropped mid-attempt still leaves its started work owed here.
/// [`Self::settle`] waits for that work, which the run awaits before it
/// records a discarded step's disposition or its own deadline result.
#[derive(Clone, Default)]
pub struct HostWork {
    /// Settlements of dropped invocations whose host work has not ended.
    pending: Arc<Mutex<Vec<Owed>>>,
}

impl fmt::Debug for HostWork {
    /// The number of settlements owed, never their futures.
    ///
    /// # Errors
    /// Returns the formatter's error when writing to it fails.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostWork")
            .field("pending", &self.pending().len())
            .finish()
    }
}

impl HostWork {
    /// Locks the owed settlements; a poisoned lock is recovered, because
    /// every holder only adds or removes whole settlements under it.
    fn pending(&self) -> std::sync::MutexGuard<'_, Vec<Owed>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Leave `settlement`, which resolves once some started host work has
    /// ended, for the next [`Self::settle`].
    pub fn adopt(&self, settlement: impl Future<Output = ()> + Send + 'static) {
        self.pending().push(Owed::new(Box::pin(settlement)));
    }

    /// Wait until the host work of every invocation dropped so far, and of
    /// any dropped while waiting, has ended.
    pub async fn settle(&self) {
        drain(&self.pending).await;
    }
}

/// One settlement owed until its host work ends.
///
/// It stays in its list while awaited and leaves only once it resolved, so
/// a waiter that is dropped mid-await leaves it owed, and to whichever
/// owner the list moves to, rather than taking it away. One waiter at a time
/// takes the future out and polls it with no lock held; dropped mid-await,
/// it puts the future back for the next. Every other waiter waits for the
/// same end instead of finding the list empty.
#[derive(Clone)]
struct Owed(
    /// The settlement, shared by every list and waiter holding this entry.
    Arc<OwedState>,
);

/// The state every clone of one [`Owed`] shares.
struct OwedState {
    /// How far the settlement has come; locked only to read or replace it,
    /// never across an await.
    progress: Mutex<Progress>,
    /// Wakes the other waiters each time the polling waiter stops, whether
    /// the settlement resolved or that waiter was dropped.
    released: Notify,
}

/// How far one owed settlement has come.
enum Progress {
    /// Unresolved, and no waiter is polling it.
    Idle(Settlement),
    /// Unresolved, and held by the [`Turn`] of the waiter polling it.
    Polling,
    /// Resolved.
    Ended,
}

impl OwedState {
    /// Locks the progress; a poisoned lock is recovered, because every
    /// holder only replaces it whole.
    fn progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the progress, taking an idle settlement for the caller to poll
    /// and leaving it marked as polled.
    fn claim(&self) -> Progress {
        let mut progress = self.progress();
        match *progress {
            Progress::Idle(_) => std::mem::replace(&mut *progress, Progress::Polling),
            Progress::Polling => Progress::Polling,
            Progress::Ended => Progress::Ended,
        }
    }
}

/// One waiter's turn polling a claimed settlement.
///
/// Its drop ends the turn: an unresolved settlement goes back for the next
/// waiter, a resolved one is recorded as ended, and the others are woken.
struct Turn<'a> {
    /// The state the settlement was claimed from.
    owed: &'a OwedState,
    /// The claimed settlement, `None` once it resolved.
    settlement: Option<Settlement>,
}

impl Drop for Turn<'_> {
    /// Records how the turn ended, then wakes every waiting waiter.
    fn drop(&mut self) {
        let progress = self
            .settlement
            .take()
            .map_or(Progress::Ended, Progress::Idle);
        *self.owed.progress() = progress;
        self.owed.released.notify_waiters();
    }
}

impl Owed {
    /// Owes `settlement` until it resolves.
    fn new(settlement: Settlement) -> Self {
        Self(Arc::new(OwedState {
            progress: Mutex::new(Progress::Idle(settlement)),
            released: Notify::new(),
        }))
    }

    /// Waits until the settlement resolved, polling it unless another
    /// waiter already is or it already resolved.
    ///
    /// # Cancellation
    /// Dropping the wait leaves the settlement unresolved and owed, for the
    /// next waiter to continue.
    async fn settle(&self) {
        loop {
            // Created before the claim, so a turn that ends between the
            // claim and the await still wakes this waiter.
            let released = self.0.released.notified();
            match self.0.claim() {
                Progress::Idle(settlement) => {
                    let mut turn = Turn {
                        owed: &self.0,
                        settlement: Some(settlement),
                    };
                    if let Some(pending) = turn.settlement.as_mut() {
                        pending.await;
                    }
                    turn.settlement = None;
                    return;
                }
                Progress::Polling => released.await,
                Progress::Ended => return,
            }
        }
    }
}

/// Await each settlement in `pending`, including ones added while waiting,
/// removing each only once it resolved and never holding the list's lock
/// across an await.
///
/// # Cancellation
/// Dropping the wait removes nothing still unresolved, so `pending`, and
/// any owner it is handed to, still owes the work.
async fn drain(pending: &Mutex<Vec<Owed>>) {
    loop {
        let next = pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned();
        let Some(owed) = next else {
            return;
        };
        owed.settle().await;
        pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|other| !Arc::ptr_eq(&other.0, &owed.0));
    }
}

impl<R: Send + 'static> ToolCallsOwner<R> {
    /// The invocation as earlier runs of its execution left it, having
    /// spent `spent` requests.
    #[must_use]
    pub fn resumed(spent: u32) -> Self {
        Self {
            calls: ToolCalls {
                inner: Arc::new(CallLog {
                    spent: AtomicU32::new(spent),
                    ceiling: AtomicU32::new(u32::MAX),
                    recorder: Mutex::default(),
                    records: Mutex::default(),
                    settlements: Mutex::default(),
                }),
            },
            orphans: None,
            room: None,
        }
    }

    /// Leave host work still owed when this owner is dropped to `work`.
    #[must_use]
    pub fn adopted_by(mut self, work: &HostWork) -> Self {
        self.orphans = Some(work.clone());
        self
    }

    /// Keep `room` for what the next attempt records, whose tool requests may
    /// spend `more` than spent so far and no other limit raises.
    pub(crate) fn hold(&mut self, room: R, more: u32) {
        self.room = Some(room);
        let ceiling = self.spent().saturating_add(more);
        self.calls.inner.ceiling.store(ceiling, Ordering::SeqCst);
    }

    /// Give back the room held.
    pub(crate) fn release(&mut self) {
        self.room = None;
    }

    /// Whether the running attempt has room for its settlement.
    pub(crate) const fn has_room(&self) -> bool {
        self.room.is_some()
    }

    /// Report the invocation's spent count to `recorder` after each request
    /// spends one, replacing any earlier recorder, so each attempt reports
    /// under its own record.
    pub fn record_with(&self, recorder: Recorder) {
        *self
            .calls
            .inner
            .recorder
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(recorder);
    }

    /// Requests the invocation has spent so far, restored spend included.
    #[must_use]
    pub fn spent(&self) -> u32 {
        self.calls.inner.spent.load(Ordering::SeqCst)
    }

    /// A handle an attempt records into, spends from, and registers its host
    /// work with; it cannot await or read that state.
    #[must_use]
    pub fn handle(&self) -> ToolCalls {
        self.calls.clone()
    }

    /// Every admitted call in start order.
    ///
    /// A call still in flight when its attempt ended keeps its arguments and
    /// recipient but returned nothing, so it has no digest, zero bytes, and a
    /// cancellation error.
    #[must_use]
    pub fn settled(&self) -> Vec<ToolCallRecord> {
        self.calls
            .lock()
            .iter()
            .map(|(record, finished)| {
                let mut record = record.clone();
                if !finished {
                    record.output_sha256 = None;
                    record.returned_bytes = 0;
                    record.error =
                        Some("cancelled: the invocation ended before the call returned".to_owned());
                }
                record
            })
            .collect()
    }

    /// Wait until the host work every attempt's session started has ended.
    ///
    /// A session registers its settlement when it opens, so this still
    /// waits after the attempt that owned the session was dropped, as when
    /// the engine timed it out.
    pub async fn settle(&self) {
        drain(&self.calls.inner.settlements).await;
    }
}

/// An attempt's handle on its invocation's [`ToolCallsOwner`].
///
/// Tool calls spend its allowance and record into it, and a session
/// registers its host-work settlement with it; only the owner awaits that
/// settlement or reads the records. A clone shares the same state.
#[derive(Clone)]
pub struct ToolCalls {
    /// Shared state.
    inner: Arc<CallLog>,
}

/// The state behind [`ToolCallsOwner`] and its [`ToolCalls`] handles.
struct CallLog {
    /// Requests spent; never refunded.
    spent: AtomicU32,
    /// The most requests ever spent within the room the attempt was admitted
    /// with; no limit until one is.
    ceiling: AtomicU32,
    /// Where each new spent count is reported.
    recorder: Mutex<Option<Recorder>>,
    /// Admitted calls in start order, each with whether it finished.
    records: Mutex<Vec<(ToolCallRecord, bool)>>,
    /// Settlements of attempts' sessions whose host work has not ended.
    settlements: Mutex<Vec<Owed>>,
}

/// Receives an invocation's spent tool-request count after each request.
pub type Recorder = Arc<dyn Fn(u32) + Send + Sync>;

/// Resolves once the host work one session's calls started has ended.
pub type Settlement = Pin<Box<dyn Future<Output = ()> + Send>>;

impl fmt::Debug for ToolCalls {
    /// The spent count and record count, never arguments.
    ///
    /// # Errors
    /// Returns the formatter's error when writing to it fails.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolCalls")
            .field("spent", &self.inner.spent.load(Ordering::SeqCst))
            .field("records", &self.lock().len())
            .finish()
    }
}

impl CallLog {
    /// Locks the settlements still owed; a poisoned lock is recovered,
    /// because every holder only adds or removes whole settlements under it.
    fn settlements(&self) -> std::sync::MutexGuard<'_, Vec<Owed>> {
        self.settlements
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl ToolCalls {
    /// Keep `settlement` for the owner's next [`ToolCallsOwner::settle`].
    pub fn defer(&self, settlement: Settlement) {
        self.inner.settlements().push(Owed::new(settlement));
    }

    /// Spend one request of `limit` and report the new count to the
    /// recorder, or return `false` once all are spent, or all the attempt
    /// was admitted with.
    pub fn spend(&self, limit: u32) -> bool {
        let limit = limit.min(self.inner.ceiling.load(Ordering::SeqCst));
        let Ok(before) = self
            .inner
            .spent
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |spent| {
                (spent < limit).then(|| spent + 1)
            })
        else {
            return false;
        };
        let recorder = self
            .inner
            .recorder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(recorder) = recorder {
            recorder(before + 1);
        }
        true
    }

    /// Record an admitted call's start, returning its slot.
    pub fn start(&self, record: ToolCallRecord) -> usize {
        let mut records = self.lock();
        records.push((record, false));
        records.len() - 1
    }

    /// Replace the call at `slot` with its finished `record`.
    ///
    /// # Panics
    /// Panics when `slot` was not returned by [`Self::start`] on these
    /// records, which only ever grow.
    pub fn finish(&self, slot: usize, record: ToolCallRecord) {
        self.lock()[slot] = (record, true);
    }

    /// The records, surviving a poisoned lock.
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(ToolCallRecord, bool)>> {
        self.inner
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    //! Settlement ownership and resumed allowances.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::sync::Notify;

    use super::{HostWork, ToolCallsOwner};

    /// Host work a test holds until it releases it.
    fn held(release: &Arc<Notify>, ended: &Arc<AtomicBool>) -> super::Settlement {
        let (release, ended) = (Arc::clone(release), Arc::clone(ended));
        Box::pin(async move {
            release.notified().await;
            ended.store(true, Ordering::SeqCst);
        })
    }

    /// Whether `waiting` is still pending after five seconds, dropping it.
    async fn pending(waiting: impl Future<Output = ()>) -> bool {
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .is_err()
    }

    /// A settlement already being awaited stays owed when its waiter is
    /// dropped: concurrent waiters keep waiting for it, it moves with its
    /// dropped owner to the run's [`HostWork`], and every waiter there
    /// finishes only once the work ends.
    ///
    /// # Panics
    /// Panics when any waiter finishes before the held work ends, or the
    /// work is not owed once its waiter is dropped.
    #[tokio::test(start_paused = true)]
    async fn an_awaited_settlement_stays_owed_when_its_waiter_is_dropped() {
        let (release, ended) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
        let work = HostWork::default();
        let owner = ToolCallsOwner::default().adopted_by(&work);
        owner.handle().defer(held(&release, &ended));

        assert!(
            pending(owner.settle()).await,
            "the active waiter is dropped"
        );
        assert!(pending(owner.settle()).await, "a later waiter still waits");
        let concurrent = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), owner.settle()),
            tokio::time::timeout(Duration::from_secs(5), owner.settle()),
        );
        assert!(
            concurrent.0.is_err() && concurrent.1.is_err(),
            "a waiter behind another's poll does not infer completion"
        );
        drop(owner);
        assert!(
            pending(work.settle()).await,
            "the dropped owner's work moves"
        );
        assert!(pending(work.settle()).await, "and stays owed after a drop");

        let settling = tokio::spawn({
            let work = work.clone();
            async move { work.settle().await }
        });
        let observer = work.settle();
        tokio::pin!(observer);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), &mut observer)
                .await
                .is_err(),
            "a second waiter waits for the first's work"
        );
        assert!(!ended.load(Ordering::SeqCst));
        release.notify_one();
        observer.await;
        settling.await.expect("settled");
        assert!(ended.load(Ordering::SeqCst), "settlement follows the work");
        assert_eq!(format!("{work:?}"), "HostWork { pending: 0 }");
    }

    /// The room of a dropped invocation is kept until the work that may still
    /// use it ends, and given back then.
    ///
    /// # Panics
    /// Panics when the room is given back early or kept afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_room_is_kept_until_its_work_ends() {
        let (release, ended) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
        let work = HostWork::default();
        let mut owner = ToolCallsOwner::resumed(0).adopted_by(&work);
        let room = Arc::new(());
        owner.hold(Arc::clone(&room), 0);
        owner.handle().defer(held(&release, &ended));
        drop(owner);
        assert!(pending(work.settle()).await, "the work goes on");
        assert_eq!(Arc::strong_count(&room), 2, "its room was given away");
        release.notify_one();
        work.settle().await;
        assert!(ended.load(Ordering::SeqCst));
        assert_eq!(Arc::strong_count(&room), 1, "its room is kept");
    }

    /// Waiters parked behind another's poll take the settlement over when
    /// that waiter is dropped, and all of them finish once the work ends.
    ///
    /// # Panics
    /// Panics when a parked waiter finishes before the held work ends, or is
    /// never woken after the polling waiter is dropped.
    #[tokio::test(start_paused = true)]
    async fn parked_waiters_take_over_from_a_dropped_one() {
        let (release, ended) = (Arc::new(Notify::new()), Arc::new(AtomicBool::new(false)));
        let owner = ToolCallsOwner::default();
        owner.handle().defer(held(&release, &ended));

        let mut polling = Box::pin(owner.settle());
        assert!(pending(&mut polling).await, "the first waiter polls");
        let parked = async { tokio::join!(owner.settle(), owner.settle()) };
        tokio::pin!(parked);
        let limit = Duration::from_secs(5);
        assert!(
            tokio::time::timeout(limit, &mut parked).await.is_err(),
            "the others wait behind it"
        );
        drop(polling);
        assert!(
            tokio::time::timeout(limit, &mut parked).await.is_err(),
            "taking over does not infer completion"
        );
        release.notify_one();
        tokio::time::timeout(limit, parked)
            .await
            .expect("every parked waiter finishes");
        assert!(ended.load(Ordering::SeqCst), "settlement follows the work");
    }

    /// An invocation with nothing spent spends its allowance afresh and one
    /// with a recorded spend resumes from it; every admitted request reports
    /// its new count to the latest recorder, and a refused one reports
    /// nothing.
    ///
    /// # Panics
    /// Panics when a resumed allowance admits a request past its limit,
    /// refuses one within it, or reports a count other than the spent one.
    #[test]
    fn resumed_invocation_continues_from_its_recorded_spend() {
        let fresh = ToolCallsOwner::default().handle();
        assert!(fresh.spend(1));
        assert!(!fresh.spend(1), "the allowance holds one request");
        let known = ToolCallsOwner::<()>::resumed(2);
        let reported = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&reported);
        known.record_with(std::sync::Arc::new(move |spent| {
            sink.lock().expect("sink").push(spent);
        }));
        assert!(known.handle().spend(4), "two of four spent leaves two");
        assert!(known.handle().spend(4));
        assert!(!known.handle().spend(4));
        assert_eq!(known.spent(), 4);
        assert_eq!(*reported.lock().expect("reports"), [3, 4]);
    }

    /// An attempt spends no request past what it was admitted with, whatever
    /// its own limit, and the next one gets what it is admitted with on top
    /// of what is spent.
    ///
    /// # Panics
    /// Panics when a request past the admitted ones is spent or one within
    /// them is refused.
    #[test]
    fn an_attempt_spends_only_what_it_was_admitted_with() {
        let mut owner = ToolCallsOwner::<()>::resumed(2);
        let calls = owner.handle();
        for more in [1, 2] {
            owner.hold((), more);
            for _ in 0..more {
                assert!(calls.spend(10));
            }
            assert!(!calls.spend(10), "one more than {more}");
        }
        assert_eq!(owner.spent(), 5);
    }
}
