//! Held, lost and unreadable storage while an execution's progress advances.

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use vala_verify_history::Pointer;
use wyrd_server_outbox::keyed_lane;
use wyrd_spec::auth::Sha256Hex;
use wyrd_testing::logs::LogCapture;
use wyrd_testing::server_journeys::github_pr::expire_receipts;

use super::{
    HISTORY, PROMPT, QueueRow, RELEASED, REVIEWED, Site, WAIT, agent_turn, spent, successor,
};

/// An unacknowledged revision selects nothing and shows nobody an approval
/// that could be lost with it, and an execution written in another outbox
/// lane does not wait for it. A claim that takes over meanwhile continues
/// from the revision before it, and the late acknowledgement then advances
/// nothing.
///
/// # Panics
/// Panics when unacknowledged work becomes visible, a sibling waits for it,
/// or its late writer moves the selection.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_acknowledgement_loses_to_the_claim_that_took_over() {
    let site = Site::start(agent_turn).await;
    let first = site.worker();
    let hold = first.fault.hold_next(HISTORY);
    let held = site.submit().await;
    tokio::time::timeout(WAIT, hold.arrived())
        .await
        .expect("the first revision is offered");

    // Writes of one lane keep their order, so the sibling is the first
    // execution written in another; those before it wait and run once too.
    let mut executions = vec![held];
    let lane = keyed_lane(&held.to_string());
    let healthy = loop {
        let sibling = site.submit().await;
        executions.push(sibling);
        if keyed_lane(&sibling.to_string()) != lane {
            break sibling;
        }
    };
    site.parked(healthy, 0).await;
    let row = site.row(held).await;
    assert_eq!((row.status.as_str(), row.accepted_revision), ("running", 0));
    let (_, served) = site.inspect(held).await;
    assert_eq!(served["execution_id"], held.to_string(), "{served}");
    assert!(
        served["approvals"].as_array().is_none_or(Vec::is_empty),
        "an unselected approval is not served: {served}"
    );

    first.stop.cancel();
    site.change(held, "lease_expires_at = statement_timestamp()")
        .await;
    let second = site.worker();
    let taken = site.parked(held, 0).await;
    hold.release();
    first.stop().await;
    assert_eq!(
        site.row(held).await.selected(),
        taken.selected(),
        "the late writer moves nothing"
    );

    for &execution in &executions {
        site.approve(execution).await;
        let done = site.until(execution, |row| row.status == "completed");
        tokio::time::timeout(PROMPT, done)
            .await
            .expect("the approval wakes the execution");
    }
    assert_eq!(
        site.calls().await,
        4 * executions.len() + 2,
        "only the unselected `review` ran again"
    );
    second.stop().await;
    site.ran(executions.len() + 1, executions.len()).await;
    site.server.shutdown().await.expect("the server stops");
}

/// Everything done while one acknowledgement is outstanding is selected in
/// the next revisions, before the claim parks. An approval given while that
/// park commits wakes nobody: a worker that replaced the first finds it by
/// the one-minute recheck alone, within the deadline the execution already
/// had. Once another claim has replaced the lease the park changes nothing.
///
/// # Panics
/// Panics when progress is not selected before the park, the approval is
/// lost or found before the recheck, or the replaced claim's park applies.
#[tokio::test(flavor = "multi_thread")]
async fn selected_work_survives_a_racing_approval_and_takeover() {
    let site = Site::start(agent_turn).await;
    let gate = site.hold().await;
    let first = site.worker();
    let hold = first.fault.hold_next(HISTORY);
    let execution = site.submit().await;
    tokio::time::timeout(WAIT, hold.arrived())
        .await
        .expect("the first revision is offered");
    while site.calls().await < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(site.row(execution).await.accepted_revision, 0);
    hold.release();
    site.held().await;
    let parking = site.row(execution).await;
    assert_eq!(parking.status, "running");
    let recorded = site.folded(execution, parking.selected()).await;
    assert_eq!(
        recorded.state.approvals.len(),
        1,
        "the approval is selected"
    );
    assert!(
        (1..=3).contains(&parking.accepted_revision),
        "what waited is recorded together: {parking:?}"
    );
    let receipt = site.approve(execution).await;
    gate.rollback().await.expect("the gate opens");
    let parked = site.parked(execution, 0).await;
    let due = parked.next_attempt_at.expect("a parked row falls due");
    let recheck = due - Utc::now();
    assert!(
        recheck > TimeDelta::seconds(30) && recheck <= TimeDelta::seconds(61),
        "the park found no decision and rechecks in a minute: {parked:?}"
    );
    first.stop().await;
    let second = site.worker();
    let idle = due - TimeDelta::seconds(1) - Utc::now();
    tokio::time::sleep(idle.to_std().expect("the recheck is ahead")).await;
    assert_eq!(
        site.row(execution).await,
        parked,
        "nothing wakes the execution before its recheck"
    );
    let resumed = site.until(execution, |row| row.status == "completed").await;
    assert!(Utc::now() >= due, "nothing but the recheck woke it");
    assert_eq!(
        resumed.created_at, parked.created_at,
        "the deadline is kept"
    );
    assert_eq!(resumed.attempts, 1, "the park gave its attempt back");
    let finished = site.folded(execution, resumed.selected()).await;
    assert_eq!(spent(&finished), RELEASED);
    site.resumed_on(execution, &finished, &receipt).await;
    assert_eq!(site.calls().await, 4);
    site.ran(1, 1).await;

    let gate = site.hold().await;
    let contested = site.submit().await;
    site.held().await;
    site.approve(contested).await;
    site.change(
        contested,
        "lease_token = gen_random_uuid(), lease_expires_at = statement_timestamp()",
    )
    .await;
    gate.rollback().await.expect("the gate opens");
    let settled = site.until(contested, |row| row.status == "completed").await;
    second.stop().await;
    assert_eq!(settled.attempts, 2, "the replaced park gives nothing back");
    assert_eq!(site.calls().await, 8, "nothing selected ran again");
    site.ran(2, 2).await;
    site.server.shutdown().await.expect("the server stops");
}

/// A lost append reply repeats the identical frame and a lost selection reply
/// is settled by reading the row before anything else is written; neither
/// starts a second branch. A repeated frame stored twice, once its receipt
/// expired, changes nothing.
///
/// # Panics
/// Panics when a retry offers anything else, work runs twice, or a history
/// does not resume.
#[tokio::test(flavor = "multi_thread")]
async fn lost_replies_are_reconciled_with_what_was_stored() {
    let logs = LogCapture::install_global().expect("the log capture installs");
    let site = Site::start(agent_turn).await;
    let worker = site.worker();
    worker.fault.lose_ack_next(HISTORY);
    let resent = site.submit().await;
    let first = site.parked(resent, 0).await;
    let offered: Vec<_> = worker
        .fault
        .sent()
        .await
        .into_iter()
        .filter(|batch| batch.table == HISTORY)
        .collect();
    assert_eq!(offered[0], offered[1], "the identical frame is sent again");
    let batches: BTreeSet<_> = offered.iter().map(|batch| batch.batch_id).collect();
    assert_eq!(batches.len(), offered.len() - 1, "and only that one");

    // Every statement that advanced a selection or tried to, and every one
    // that read a selection back, in the order they ran.
    let statements = || {
        let text = logs.text();
        text.lines()
            .filter_map(|line| {
                let select = line.contains("AS u(execution_id, lease_token, revision, digest");
                let observe = line.contains("AS r(execution_id, lease_token)");
                (select || observe).then_some(if select { "select" } else { "observe" })
            })
            .collect::<Vec<_>>()
    };
    let advances = |row: &QueueRow| usize::try_from(row.accepted_revision).expect("a revision");
    let answered = statements();
    assert_eq!(
        answered,
        vec!["select"; advances(&first)],
        "an answered selection is one statement and reads nothing back"
    );
    worker.crash.lose_next_selection_reply();
    let reread = site.submit().await;
    let second = site.parked(reread, 0).await;
    let mut reconciled = vec!["select"; advances(&second)];
    reconciled.insert(1, "observe");
    assert_eq!(
        statements()[answered.len()..],
        reconciled,
        "one read settles the unanswered selection, and nothing is written before it or again"
    );
    worker.stop().await;

    for (execution, row) in [(resent, &first), (reread, &second)] {
        let history = site.history(execution).await;
        let frames = history.frames(i64::MAX).await.expect("the history reads");
        assert_eq!(
            frames.len(),
            usize::try_from(row.accepted_revision).expect("a revision") + 1,
            "one frame is stored for each selected revision"
        );
        expire_receipts(&site.server, &[HISTORY]).await;
        site.store(&frames).await;
        let repeated = history.frames(i64::MAX).await.expect("the history reads");
        assert_eq!(
            repeated.len(),
            2 * frames.len(),
            "every frame is there twice"
        );
    }
    let worker = site.worker();
    for execution in [resent, reread] {
        site.approve(execution).await;
        site.until(execution, |row| row.status == "completed").await;
    }
    worker.stop().await;
    assert_eq!(site.calls().await, 8, "nothing ran twice");
    site.ran(2, 2).await;
    site.server.shutdown().await.expect("the server stops");
}

/// A writer whose predecessor is no longer the selected one stops, even while
/// its lease holds, and what it stored never enters the selected history.
///
/// # Panics
/// Panics when the diverged writer moves the selection or the next claim
/// follows anything but the selected revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_diverged_writer_stops_and_its_branch_is_never_followed() {
    let site = Site::start(agent_turn).await;
    let first = site.worker();
    let hold = first.fault.hold_next(HISTORY);
    let execution = site.submit().await;
    tokio::time::timeout(WAIT, hold.arrived())
        .await
        .expect("the first revision is offered");
    let input = site.row(execution).await.selected();
    let other = successor(&site.folded(execution, input).await.chain);
    site.store(&other.frames().collect::<Vec<_>>()).await;
    site.repoint(execution, other.pointer()).await;
    hold.release();
    first.stop().await;
    let stopped = site.row(execution).await;
    assert_eq!(stopped.selected(), other.pointer(), "the selection stands");
    assert_eq!(stopped.result_id, None);

    let second = site.worker();
    let parked = site.parked(execution, 1).await;
    second.stop().await;
    let after: Vec<_> = site
        .history(execution)
        .await
        .frames(parked.accepted_revision)
        .await
        .expect("the history reads")
        .into_iter()
        .filter(|frame| frame.header.pointer.revision == 2)
        .filter_map(|frame| frame.header.parent)
        .map(|parent| parent.predecessor)
        .collect();
    assert_eq!(after, [other.pointer().digest], "the one branch continues");
    site.folded(execution, parked.selected()).await;
    site.server.shutdown().await.expect("the server stops");
}

/// A read that breaks off after valid frames, a history in a format this
/// worker does not run and a corrupt predecessor are each reported as what
/// they are, on the last claim, and cost nothing. Such an execution can still
/// be cancelled, and one whose verified history is selected again resumes.
///
/// # Panics
/// Panics when a refusal is misreported, spends anything, or the restored
/// execution repeats work.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_history_is_named_and_costs_nothing() {
    let logs = LogCapture::install_global().expect("the log capture installs");
    let site = Site::start(agent_turn).await;
    let worker = site.worker();
    let execution = site.submit().await;
    let abandoned = site.submit().await;
    let good = site.parked(execution, 0).await.selected();
    site.parked(abandoned, 0).await;
    worker.stop().await;
    let receipt = site.approve(execution).await;
    site.change(execution, "attempts = max_attempts - 1").await;
    site.ran(2, 0).await;
    let evidence = site
        .history(execution)
        .await
        .frames(good.revision)
        .await
        .expect("the history reads");

    let unavailable = "execution_state_unavailable";
    // Publication reads history too, so one lost read could be its own.
    site.server.fail_queries_after_batch(true);
    site.refused(&logs, execution, unavailable, "state is unavailable")
        .await;
    site.server.fail_queries_after_batch(false);

    let genuine = successor(&site.folded(execution, good).await.chain);
    let mut newer: Vec<_> = genuine.frames().collect();
    for frame in &mut newer {
        frame.header.format += 1;
        frame.header.pointer.digest = Sha256Hex::from([7; 32]);
    }
    site.store(&newer).await;
    site.repoint(execution, newer[0].header.pointer).await;
    let incompatible = "execution_state_incompatible";
    site.refused(
        &logs,
        execution,
        incompatible,
        "execution state format 2 is not a format",
    )
    .await;

    let last = successor(&genuine.chain());
    let mut corrupt: Vec<_> = genuine
        .frames()
        .map(vala_verify_history::Frame::into_owned)
        .collect();
    let bytes = corrupt[0].bytes.to_mut();
    *bytes.last_mut().expect("a payload") ^= 1;
    site.store(&corrupt).await;
    site.store(&last.frames().collect::<Vec<_>>()).await;
    site.repoint(execution, last.pointer()).await;
    site.refused(&logs, execution, unavailable, "is corrupt")
        .await;

    let nowhere = Pointer {
        revision: good.revision,
        digest: Sha256Hex::from([9; 32]),
    };
    site.repoint(abandoned, nowhere).await;
    site.cancel(abandoned).await;

    let kept = site
        .history(execution)
        .await
        .frames(good.revision)
        .await
        .expect("the history reads");
    assert_eq!(kept, evidence, "the evidence is untouched");
    site.repoint(execution, good).await;
    assert_eq!(
        spent(&site.folded(execution, good).await),
        REVIEWED,
        "no refusal charged the budget"
    );
    let calls = site.calls().await;
    let worker = site.worker();
    let settled = site.until(execution, |row| row.status == "completed").await;
    worker.stop().await;
    assert_eq!(site.calls().await, calls + 2, "only `publish` ran");
    site.ran(2, 1).await;
    let resumed = site.folded(execution, settled.selected()).await;
    assert_eq!(spent(&resumed), RELEASED, "as if nothing had been refused");
    site.resumed_on(execution, &resumed, &receipt).await;
    site.server.shutdown().await.expect("the server stops");
}
