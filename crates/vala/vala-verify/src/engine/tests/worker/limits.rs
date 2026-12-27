//! What an execution may record and hold in memory: steps admitted within
//! their maximum, and work that waits, defers or ends when there is no room.

use std::borrow::Cow;

use vala_verify_history::{Chain, Extent, FRAME_BYTES, Fact, Footprint};

use super::*;
use crate::claim::EXECUTION_EXHAUSTED;

/// A Verifier of two independent steps that each might record much, and one
/// that records little.
fn competing() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "steps": [
            { "id": "wide", "action": agent(
                "Weigh {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "broad", "action": agent(
                "Weigh again {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "narrow", "action": agent(
                "Glance {{answer}}.", json!({ "answer": "inputs.answer" })) }
        ],
        "requirements": [
            equals("weighed", "steps.wide.output.outcome", json!("passed")),
            equals("again", "steps.broad.output.outcome", json!("passed"))
        ]
    })
}

/// While one step that might record much is open, another that fits alone but
/// not beside it, by bytes or by facts, reaches nothing, however long the
/// first takes; a small one goes on beside it. Once the first settled with
/// less than it might have, the other runs, and the execution completes
/// having asked every step once. Cancelled instead, it ends without the other
/// ever starting. Either way no memory is kept.
///
/// # Panics
/// Panics when the waiting step reaches a tool or the provider, small work
/// waits, unused room is lost, or memory is kept.
#[tokio::test(start_paused = true)]
async fn steps_that_do_not_fit_together_run_apart() {
    let bytes = EffectBound {
        result_bytes: Extent::LIMIT.bytes / 3,
        ..BOUND
    };
    let facts = EffectBound {
        tool_calls: 30_000,
        ..BOUND
    };
    for (bound, cancelled) in [(bytes, false), (facts, false), (bytes, true)] {
        let case = format!("{bound:?}, cancelled: {cancelled}");
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents = Arc::new(Agents {
            bounds: [("wide", Some(bound)), ("broad", Some(bound))].into(),
            held: Some(("Weigh ", Semaphore::new(0))),
            ..Agents::default()
        });
        let cards = registered(competing());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let key = submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        let stop = CancellationToken::new();
        let called = || {
            let mut calls = agents.calls();
            calls.retain(|(step, _)| step != "narrow");
            calls
        };
        let watched = async {
            until("the small step's end", || agents.reads() == 1).await;
            tokio::time::sleep(LEASE).await;
            assert_eq!(called().len(), 1, "{case}: both were started");
            assert_eq!(agents.calls().len(), 2, "{case}");
            assert_eq!(agents.requests().len(), 3, "{case}");
            if cancelled {
                queue.cancel(key);
                tokio::time::sleep(LEASE).await;
            } else {
                let (_, release) = agents.held.as_ref().expect("a hold");
                release.add_permits(Semaphore::MAX_PERMITS);
                until("the completion", || !queue.settled().is_empty()).await;
            }
            stop.cancel();
        };
        tokio::join!(engine.run_worker(&worker, stop.clone()), watched);

        if cancelled {
            assert_eq!(called().len(), 1, "{case}: it started after all");
            assert_eq!(queue.settled(), [], "{case}");
        } else {
            let mut calls = called();
            calls.sort();
            let once = |step: &str| (step.to_owned(), 1);
            assert_eq!(calls, [once("broad"), once("wide")], "{case}");
            assert_eq!(agents.requests().len(), 6, "{case}: a step ran twice");
            assert_eq!(outcome(&recording)["verdict"], "passed", "{case}");
        }
        agents.live.lock().expect("live state").take();
        assert_eq!(recording.history.ledger.used(), 0, "{case}: memory is kept");
    }
}

/// Three steps that run at once each read a source within their own maximum,
/// and none is charged for what the others read. One admitted without any
/// evidence ends the execution when it reads the same source, though another
/// is still running with all of its own allowance unused.
///
/// # Panics
/// Panics when a step pays for another's source or reads on another's
/// allowance.
#[tokio::test(start_paused = true)]
async fn no_step_reads_on_the_allowance_of_another() {
    let none = EffectBound {
        evidence_bytes: 0,
        ..BOUND
    };
    for (case, bound, held) in [
        ("its own", BOUND, None),
        ("another's", none, Some("Weigh ")),
    ] {
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents = Arc::new(Agents {
            bounds: [("narrow", Some(bound))].into(),
            source: Some(900),
            held: held.map(|prompt| (prompt, Semaphore::new(0))),
            ..Agents::default()
        });
        let cards = registered(competing());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        run_until(&engine, &worker, case, || !queue.settled().is_empty()).await;

        assert_eq!(agents.calls().len(), 3, "{case}: they run together");
        match (held, &queue.settled()[..]) {
            (None, [ClaimSettlement::Complete(_)]) => {
                let evidence = &recording.results.accepted()[0].outcome.evidence;
                assert_eq!(evidence.len(), 3, "{case}");
            }
            (Some(_), [ClaimSettlement::Terminate(_, error)]) => {
                assert_eq!(error.code, EXECUTION_EXHAUSTED, "{case}");
                assert_eq!(agents.reads(), 1, "{case}");
            }
            (_, settled) => panic!("{case}: {settled:?}"),
        }
        agents.live.lock().expect("live state").take();
        assert_eq!(recording.history.ledger.used(), 0, "{case}: memory is kept");
    }
}

/// Two steps running at once both read one large source and each another of
/// its own. The source is owed once, by the step that read it first, so what
/// is left still has room for the step after them and the execution completes.
/// Owed by each of them instead, the same reads leave none: the last step
/// never starts and the execution ends exhausted.
///
/// # Panics
/// Panics when the two do not run together, a shared source is owed twice, or
/// the history has room for both copies.
#[tokio::test(start_paused = true)]
async fn a_source_two_steps_share_is_owed_once() {
    /// The size of the source both steps read.
    const SHARED: usize = 4 * 1024 * 1024;
    let reading = EffectBound {
        evidence_bytes: SHARED as u64 + 4 * 1024,
        ..BOUND
    };
    // Its room, twice the result it returns, leaves one and a half times the
    // shared source for everything before it.
    let last = EffectBound {
        result_bytes: (Extent::ORDINARY.bytes - SHARED as u64 * 3 / 2) / 2,
        ..BOUND
    };
    let spec = json!({
        "inputs": { "answer": { "type": "json" } },
        "steps": [
            { "id": "wide", "action": agent(
                "Weigh {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "broad", "action": agent(
                "Weigh again {{answer}}.", json!({ "answer": "inputs.answer" })) },
            { "id": "last", "action": agent("Finish {{wide}} {{broad}}.", json!({
                "wide": "steps.wide.output", "broad": "steps.broad.output" })) }
        ],
        "requirements": [equals("ended", "steps.last.output.outcome", json!("passed"))]
    });
    for twice in [false, true] {
        let case = format!("owed twice: {twice}");
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents = Arc::new(Agents {
            bounds: [
                ("wide", Some(reading)),
                ("broad", Some(reading)),
                ("last", Some(last)),
            ]
            .into(),
            source: Some(900),
            shared: Some((SHARED, twice)),
            held: Some(("Weigh ", Semaphore::new(0))),
            ..Agents::default()
        });
        let cards = registered(spec.clone());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        let stop = CancellationToken::new();
        let watched = async {
            until("both steps to run", || agents.requests().len() == 2).await;
            assert_eq!(agents.reads(), 0, "{case}: one read before both ran");
            let (_, release) = agents.held.as_ref().expect("a hold");
            release.add_permits(Semaphore::MAX_PERMITS);
            until("the end", || !queue.settled().is_empty()).await;
            stop.cancel();
        };
        tokio::join!(engine.run_worker(&worker, stop.clone()), watched);

        match (twice, &queue.settled()[..]) {
            (false, [ClaimSettlement::Complete(_)]) => {
                assert_eq!(outcome(&recording)["verdict"], "passed", "{case}");
                let evidence = &recording.results.accepted()[0].outcome.evidence;
                let read: Vec<_> = evidence.keys().map(SlotName::as_str).collect();
                assert_eq!(read, ["read_0", "read_1", "read_2", "shared"], "{case}");
            }
            (true, [ClaimSettlement::Terminate(_, error)]) => {
                assert_eq!(error.code, EXECUTION_EXHAUSTED, "{case}");
                assert_eq!(agents.reads(), 2, "{case}: both steps read");
                assert_eq!(agents.calls().len(), 2, "{case}: the last started");
            }
            (_, settled) => panic!("{case}: {settled:?}"),
        }
        agents.live.lock().expect("live state").take();
        assert_eq!(recording.history.ledger.used(), 0, "{case}: memory is kept");
    }
}

/// An execution whose next step has no maximum, or whose history already
/// holds the most bytes or facts ordinary work may, reaches nothing and ends
/// with one stable failure, which fits what was kept for it. A worker that
/// died before delivering that failure is followed by one that reads the full
/// history and delivers the same.
///
/// # Panics
/// Panics when a step runs, the failure is lost or changes, or the execution
/// stays unfinished.
#[tokio::test(start_paused = true)]
async fn an_execution_that_cannot_go_on_ends_with_a_failure() {
    let ordinary = Extent::ORDINARY;
    for (case, bound, fills) in [
        ("no maximum", None, None),
        (
            "no bytes left",
            Some(BOUND),
            Some(Extent {
                facts: 0,
                ..ordinary
            }),
        ),
        (
            "no facts left",
            Some(BOUND),
            Some(Extent {
                bytes: 0,
                ..ordinary
            }),
        ),
    ] {
        let cards = registered(dependent());
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        queue.fail_next(usize::MAX);
        let agents = Arc::new(Agents {
            bounds: [("review", bound)].into(),
            ..Agents::default()
        });
        let filled = |queue: &MemoryQueue, key| {
            let history = &recording.history;
            let input = history.inspect(key, queue.selected(key)).expect("it reads");
            let full = fills.map(|fills| full(input.chain, fills));
            let Some((full, chain)) = full else {
                return;
            };
            history.frames.lock().expect("frames").extend(full);
            let end = chain.selected();
            queue.executions.lock().expect("queue").queued[0].selected = Some(end);
        };
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let key = submit(&engine, &cards);
        filled(&queue, key);
        let start = queue.selected(key);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        run_until(&engine, &worker, case, || queue.offers() > 0).await;
        agents.assert_idle(case);
        let end = advanced(&queue.advances(), start);
        let history = recording.history.inspect(key, end).expect("it reads");
        let used = history.chain.extent();
        assert!(used.fits(Extent::LIMIT), "{case}: {used:?}");
        assert_eq!(used.fits(ordinary), fills.is_none(), "{case}: {used:?}");
        let failure = history.state.failure.expect("a selected failure");
        assert_eq!(failure.error.code, EXECUTION_EXHAUSTED, "{case}");
        assert_eq!(history.state.invocations, [], "{case}");

        let fresh = MemoryQueue::default();
        let row = queue.executions.lock().expect("queue").queued[0].clone();
        fresh.executions.lock().expect("queue").queued = vec![row];
        let frames = recording.history.frames.lock().expect("frames").clone();
        let recording = answering(frames);
        let after = Arc::new(Agents::default());
        let engine = VerificationEngine::new((), recording.clone(), fresh.clone());
        let worker = MemoryWorker::new(&recording, &cards, &after, true);
        run_until(&engine, &worker, case, || !fresh.settled().is_empty()).await;
        after.assert_idle(case);
        let ended = ClaimSettlement::Terminate(failure.status, failure.error);
        assert_eq!(fresh.settled(), [ended], "{case}");
        assert_eq!(fresh.advances(), [], "{case}: it was decided twice");
    }
}

/// The frames of the revision after `chain` that takes its history to exactly
/// the bytes or the facts of `fills`, whichever is not zero, and their chain.
///
/// # Panics
/// Panics when no revision does.
fn full(chain: Chain, fills: Extent) -> (Vec<Frame<'static>>, Chain) {
    let ledger = ByteLedger::new(u64::MAX);
    let turn = |length: usize| Fact::Turn {
        session: Cow::Borrowed("s"),
        turn: Cow::Owned(json!("x".repeat(length))),
    };
    let left = fills.less(chain.extent());
    let mut facts = Facts::new(&ledger);
    if left.facts == 0 {
        let empty = Extent::encoded(&turn(0)).expect("it encodes");
        let (prefix, frame) = (8, FRAME_BYTES as u64);
        let header = Extent::fact(0).bytes - prefix;
        let headers = left.bytes.div_ceil(frame + header) * header;
        let length = usize::try_from(left.bytes - headers - prefix - empty).expect("addressable");
        assert!(facts.capture_if(&turn(length), |added, _| added.bytes == left.bytes));
    }
    for _ in 0..left.facts {
        assert!(facts.capture_if(&turn(0), |_, _| true));
    }
    let next = chain.next(facts).expect("it fits the whole limit");
    (next.frames().map(Frame::into_owned).collect(), next.chain())
}

/// Without memory for what its next step may record, an execution defers: no
/// step starts, no attempt is spent and nothing is recorded. With memory
/// again it completes.
///
/// # Panics
/// Panics when pressure starts a step, spends an attempt, records progress or
/// ends the execution.
#[tokio::test(start_paused = true)]
async fn memory_pressure_only_defers() {
    let cards = registered(dependent());
    let restarted = (answering(Vec::new()), MemoryQueue::default());
    let (recording, queue) = &restarted;
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    submit(&engine, &cards);
    let ledger = &recording.history.ledger;
    let elsewhere = ledger.try_charge(ledger.available() - (1 << 16));
    let elsewhere = elsewhere.expect("free memory");
    deferred("no memory", RUNTIME_BUSY, &cards, &restarted).await;
    drop(elsewhere);
    queue.executions.lock().expect("queue").settled.clear();
    let agents = Arc::new(Agents::default());
    complete(
        &engine,
        &MemoryWorker::new(recording, &cards, &agents, true),
    )
    .await;
    assert_eq!(outcome(recording)["verdict"], "passed");
}

/// More unselected batches and repeated copies than a whole history may hold
/// change nothing about a restart: it takes the same next step once, with the
/// same requests, and needs no more memory than among a few of them but the
/// frame in hand.
///
/// # Panics
/// Panics when a loser is followed, a step differs or repeats, or memory
/// grows with what was not selected.
#[tokio::test(start_paused = true)]
async fn losers_change_neither_the_next_step_nor_its_memory() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    let crashed = Crashed::parking(&cards).await;
    let mut peaks = Vec::new();
    for (case, losers) in [("clean", 0), ("a few", 1), ("beyond the limit", 60)] {
        let restarted = crashed.restarted();
        let history = &restarted.0.history;
        let elsewhere = ByteLedger::new(u64::MAX);
        let mut noise = Vec::new();
        for revision in crashed.advances.iter().map(Selection::previous) {
            let chain = history.inspect(crashed.key, revision).expect("it reads");
            for loser in 0..losers {
                let mut facts = Facts::new(&elsewhere);
                let turn = Fact::Turn {
                    session: Cow::Borrowed("lost"),
                    turn: Cow::Owned(json!([loser, "x".repeat(300_000)])),
                };
                assert!(facts.capture_if(&turn, |_, _| true));
                let loser = chain.chain.next(facts).expect("it fits");
                noise.extend(loser.frames().map(Frame::into_owned));
            }
        }
        for _ in 0..losers {
            noise.extend(crashed.frames.iter().cloned());
        }
        let bytes = noise.iter().map(|frame| frame.bytes.len()).sum::<usize>();
        if losers == 60 {
            assert!(bytes as u64 > Extent::LIMIT.bytes, "{bytes}");
        }
        history.frames.lock().expect("frames").extend(noise);
        resumed(case, &cards, &whole, &crashed, &restarted).await;
        peaks.push(history.ledger.peak());
    }
    assert_eq!(peaks[1], peaks[2], "losers accumulate");
    assert!(peaks[2] <= peaks[0] + FRAME_BYTES as u64, "{peaks:?}");
}

/// An input that is small as stored and large as decoded is admitted by its
/// decoded size. With memory for several of its stored copies an execution
/// only defers, starting nothing; so it does with memory to decode it and not
/// for the copies its run makes, which gets it as far as dispatch. With
/// memory for all of them it completes, and its delivery keeps none.
///
/// # Panics
/// Panics when it is decoded into memory nobody has, a refused run copied it,
/// the second refusal comes before it was decoded, or memory is kept.
#[tokio::test(start_paused = true)]
async fn a_compact_input_waits_for_the_memory_it_decodes_into() {
    let cards = registered(dependent());
    let restarted = (answering(Vec::new()), MemoryQueue::default());
    let (recording, queue) = &restarted;
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let items = 100_000;
    let answer = json!({ "items": vec![0; items] });
    let decoded = Footprint::of(&answer).expect("it encodes").decoded;
    submit_over(&engine, &cards, answer);
    let ledger = &recording.history.ledger;
    // It is decoded through buffers as large, and its run then copies it
    // twice beside it.
    for (case, free, dispatched) in [
        ("not decoded", 8 * items as u64, false),
        ("not copied", decoded * 5 / 2, true),
    ] {
        let elsewhere = ledger.try_charge(ledger.available() - free);
        let elsewhere = elsewhere.expect("free memory");
        let agents = deferred(case, RUNTIME_BUSY, &cards, &restarted).await;
        assert_eq!(agents.copies.load(Ordering::SeqCst), 0, "{case}: copied");
        let reached = agents.live.lock().expect("live state").take();
        assert_eq!(reached.is_some(), dispatched, "{case}");
        drop(reached);
        assert_eq!(ledger.available(), free, "{case}: memory is kept");
        drop(elsewhere);
    }
    queue.executions.lock().expect("queue").settled.clear();
    let agents = Arc::new(Agents::default());
    let worker = MemoryWorker::new(recording, &cards, &agents, true);
    complete(&engine, &worker).await;
    assert_eq!(agents.copies.load(Ordering::SeqCst), 1);
    agents.live.lock().expect("live state").take();
    assert_eq!(ledger.used(), 0, "a delivery keeps memory");
}

/// A Verifier whose step `first` is asked to `prompt` over `answer`, and is
/// followed by `after`.
fn followed(prompt: &str) -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "steps": [
            { "id": "first", "action": agent(
                &format!("{prompt} {{{{answer}}}}."), json!({ "answer": "inputs.answer" })) },
            { "id": "after", "action": agent(
                "Finish {{first}}.", json!({ "first": "steps.first.output" })) }
        ],
        "requirements": [equals("ended", "steps.after.output.outcome", json!("passed"))]
    })
}

/// An attempt that tries to go past the maximum it was admitted with, though
/// its history has nearly everything left, is stopped before the effect: the
/// provider gets no call whose turn has no room, the tool no run past its
/// count, and nothing after a result or a source it had no room for starts.
/// One that stays within reaches the end, its sources in the outcome.
///
/// # Panics
/// Panics when an excess reaches the provider or the tool, later work starts,
/// or the execution ends otherwise.
#[tokio::test(start_paused = true)]
async fn an_attempt_past_its_maximum_reaches_nothing_more() {
    let turns = |records| EffectBound { records, ..BOUND };
    let short = |record_bytes| EffectBound {
        record_bytes,
        ..BOUND
    };
    let returns = |result_bytes| EffectBound {
        result_bytes,
        ..BOUND
    };
    let calls = |tool_calls| EffectBound {
        tool_calls,
        ..BOUND
    };
    let ends = Some(EXECUTION_EXHAUSTED);
    // The prompt, bound, source read, provider calls with tool runs, and
    // failure.
    for (case, prompt, bound, source, (requests, reads), failure) in [
        ("within", "Review", BOUND, Some(900), (4, 2), None),
        ("a first turn", "Probe", turns(0), None, (0, 0), ends),
        ("a second turn", "Probe", turns(1), None, (1, 1), ends),
        ("a third turn", "Probe", turns(2), None, (2, 2), ends),
        ("a long turn", "Probe", short(10), None, (1, 1), ends),
        ("a second read", "Probe", calls(1), None, (2, 1), None),
        ("a long result", "Review", returns(10), None, (2, 1), ends),
        ("a long source", "Review", BOUND, Some(1100), (2, 1), ends),
    ] {
        let cards = registered(followed(prompt));
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents = Arc::new(Agents {
            bounds: [("first", Some(bound))].into(),
            source,
            ..Agents::default()
        });
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        run_until(&engine, &worker, case, || !queue.settled().is_empty()).await;

        assert_eq!(agents.requests().len(), requests, "{case}");
        assert_eq!(agents.reads(), reads, "{case}");
        let settled = queue.settled();
        let [ended] = &settled[..] else {
            panic!("{case}: {settled:?}");
        };
        match (failure, ended) {
            (Some(code), ClaimSettlement::Terminate(_, error)) => {
                assert_eq!(error.code, code, "{case}");
                assert_eq!(agents.calls().len(), 1, "{case}: later work started");
            }
            (None, ClaimSettlement::Complete(_)) => {
                let evidence = &recording.results.accepted()[0].outcome.evidence;
                let read = if source.is_some() { reads } else { 0 };
                assert_eq!(evidence.len(), read, "{case}");
            }
            _ => panic!("{case}: {ended:?}"),
        }
        agents.live.lock().expect("live state").take();
        assert_eq!(recording.history.ledger.used(), 0, "{case}: memory is kept");
    }
}
