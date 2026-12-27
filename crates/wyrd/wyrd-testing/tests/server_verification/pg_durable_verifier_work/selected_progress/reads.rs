//! What a claim reads to resume, whatever the size of its history.

use chrono::Duration;
use tracing::Instrument as _;
use vala_verify_history::{Candidate, Chain, HistoryKey, Pointer};
use wyrd_spec::ids::ExecutionId;
use wyrd_testing::StatementCapture;

use super::{Site, agent_turn, successor};

impl Site {
    /// Record `revisions` more revisions of `execution` after `input`, select
    /// the last, and return its chain and what was written.
    ///
    /// # Panics
    /// Panics when the history cannot be read, stored or selected.
    async fn grow(
        &self,
        execution: ExecutionId,
        input: Pointer,
        revisions: i64,
    ) -> (Chain, Vec<Candidate>) {
        let mut chain = self.folded(execution, input).await.chain;
        let mut written = Vec::<Candidate>::new();
        for _ in 0..revisions {
            written.push(successor(&chain));
            chain = written[written.len() - 1].chain();
        }
        let frames: Vec<_> = written.iter().flat_map(Candidate::frames).collect();
        if !frames.is_empty() {
            self.store(&frames).await;
            self.repoint(execution, chain.selected()).await;
        }
        (chain, written)
    }
}

/// The queue row's pair arrives with the claim, so an attempt reads its
/// history in one Bifrost statement and no further queue read, whether it
/// holds its input alone or fifty revisions more.
///
/// # Panics
/// Panics when a claim needs another statement, does not resume from the last
/// revision, or the statement does not restrict its scan to one execution of
/// one admission day, or it opens a file of another day.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_reads_any_history_in_one_statement() {
    let capture = StatementCapture::installed(&["verification.attempt"]);
    let site = Site::start(agent_turn).await;
    for revisions in [0_i64, 50] {
        let execution = site.submit_to(&site.assertion).await;
        // A queue read inside an attempt is seen, so an empty log below means
        // none ran.
        let _ = capture.take();
        let row = site
            .row(execution)
            .instrument(tracing::info_span!("verification.attempt"))
            .await;
        assert_eq!(capture.take().len(), 1, "the capture sees queue reads");
        let input = row.selected();
        let (chain, written) = site.grow(execution, input, revisions).await;
        let frames: Vec<_> = written.iter().flat_map(Candidate::frames).collect();
        let read = site.history(execution).await;
        let known = read.frames(revisions).await.expect("the history reads");
        assert_eq!(known.len(), written.len() + 1, "one row per revision");

        let _ = (capture.take(), capture.take_submissions());
        let worker = site.worker();
        let settled = site.until(execution, |row| row.status == "completed").await;
        assert!(settled.accepted_revision > revisions, "{settled:?}");
        worker.stop().await;
        assert_eq!(capture.take_submissions(), 1, "at {revisions} revisions");
        assert_eq!(capture.take(), [], "at {revisions} revisions");

        if revisions == 0 {
            continue;
        }
        // The same execution under another admission day is another partition.
        let key = chain.key();
        let elsewhere = HistoryKey {
            admission_at: key.admission_at - Duration::days(3),
            ..key
        };
        let moved: Vec<_> = frames
            .into_iter()
            .map(|mut frame| {
                frame.header.key = elsewhere;
                frame
            })
            .collect();
        site.store(&moved).await;
        site.server.flush_bifrost().await.expect("Scribe flushes");
        let plan = read.plan(revisions).await.expect("the read plans");
        let scan = plan
            .lines()
            .find(|line| line.contains("DataSourceExec"))
            .unwrap_or_else(|| panic!("no stored files are scanned: {plan}"));
        let (_, pushed) = scan.split_once("predicate:").expect("a pushed predicate");
        for column in ["execution_id@", "admission_at@", "sequence@"] {
            assert!(
                pushed.contains(column),
                "{column} is not pushed down: {plan}"
            );
        }
        // Both days are published, and each read opens its own day's files.
        let published = site
            .server
            .published_hot_files_for_test(key.tenant, "bifrost.verification", "execution_history")
            .await
            .expect("published files read");
        let stored = |key: &HistoryKey| {
            let day = key
                .admission_at
                .format("/partition_start=%Y-%m-%dT")
                .to_string();
            let files = published.iter();
            files.filter(|file| file.object_key.contains(&day)).count()
        };
        assert!(stored(&key) > 0 && stored(&elsewhere) > 0, "{published:?}");
        let moved = site.history_of(elsewhere).await.plan(revisions).await;
        for (key, plan, rows) in [
            (&key, &plan, known.len()),
            (&elsewhere, &moved.expect("the read plans"), written.len()),
        ] {
            let opened: usize = plan
                .split("files_opened=")
                .skip(1)
                .filter_map(|rest| rest.split(',').next()?.parse::<usize>().ok())
                .sum();
            assert!(
                (1..=stored(key)).contains(&opened),
                "a read opens files of another admission day: {plan}"
            );
            assert!(plan.contains(&format!("output_rows={rows},")), "{plan}");
        }
        assert_eq!(plan.matches("SortExec").count(), 1, "{plan}");
        assert!(plan.contains("SortExec: expr=[sequence@1 DESC]"), "{plan}");
    }
    site.server.shutdown().await.expect("the server stops");
}

/// One detail read costs the same whether the execution recorded one more
/// revision or fifty: live, one queue read and then one Bifrost statement;
/// retired, one Bifrost statement alone, whose scans of both tables are
/// restricted to the execution and which returns each frame once.
///
/// # Panics
/// Panics when a read costs another statement at either size, returns other
/// detail once the queue row is gone, or scans without its restriction.
#[tokio::test(flavor = "multi_thread")]
async fn a_detail_costs_one_statement_whatever_its_history() {
    let capture = StatementCapture::installed(&["detail.request"]);
    let site = Site::start(agent_turn).await;
    let mut costs = Vec::new();
    for revisions in [1_i64, 50] {
        let execution = site.submit_to(&site.assertion).await;
        let input = site.row(execution).await.selected();
        site.grow(execution, input, revisions).await;
        let worker = site.worker();
        let settled = site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
        worker.stop().await;
        site.server.flush_bifrost().await.expect("Scribe flushes");
        let read = site.history(execution).await;

        // The first read warms what every request shares.
        let live = site.detail(&site.editor, execution).await;
        let mut measured = Vec::new();
        for retired in [false, true] {
            if retired {
                site.retire(execution).await;
            }
            let _ = (capture.take(), capture.take_submissions());
            let detail = site
                .detail(&site.editor, execution)
                .instrument(tracing::info_span!("detail.request"))
                .await;
            assert_eq!(detail, live, "retired: {retired}");
            assert_eq!(
                detail["outcome"]["evidence"]["answer"],
                serde_json::json!({"kind": "json", "value": 1}),
                "{detail}"
            );
            let statements = capture.take();
            let queued = statements
                .iter()
                .filter(|(_, sql)| sql.contains("wyrd.verification_queue"));
            assert_eq!(queued.count(), 1, "{statements:?}");
            assert_eq!(capture.take_submissions(), 1, "retired: {retired}");
            measured.push(statements.len());
        }
        costs.push(measured);

        let plan = read.plan_published().await.expect("the read plans");
        let scans: Vec<_> = plan
            .lines()
            .filter(|line| line.contains("DataSourceExec"))
            .collect();
        assert!(scans.len() >= 2, "both tables are scanned: {plan}");
        for scan in scans {
            let (_, pushed) = scan.split_once("predicate:").expect("a pushed predicate");
            assert!(pushed.contains("execution_id@"), "{plan}");
        }
        let frames = read.frames(settled.accepted_revision).await;
        let rows = frames.expect("the history reads").len();
        assert!(rows > usize::try_from(revisions).expect("a count"));
        assert!(plan.contains(&format!("output_rows={rows},")), "{plan}");
    }
    assert_eq!(costs[0], costs[1], "fifty revisions cost what one does");
    site.server.shutdown().await.expect("the server stops");
}
