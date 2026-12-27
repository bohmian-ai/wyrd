//! What a claim reads to resume, whatever the size of its history.

use arrow::array::{AsArray as _, RecordBatch};
use arrow::datatypes::DataType;
use chrono::{Duration, SecondsFormat};
use serde_json::Value;
use tracing::Instrument as _;
use vala_verify_history::{Candidate, Chain, Extent, HistoryKey, Pointer};
use wyrd_runtime::Permission;
use wyrd_spec::ids::ExecutionId;
use wyrd_testing::StatementCapture;
use wyrd_testing::lock_waits::forget_read_cuts;
use wyrd_testing::server_journeys::github_pr::expire_receipts;

use super::memory::long;
use super::publication::EXECUTIONS;
use super::{HISTORY, Site, agent_turn, successor};
use crate::pg_verification_routes::user;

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

    /// One detail of `execution` read once every cache is warm, and each
    /// statement it cost; `capture` holds the rest of its cost.
    ///
    /// What a flush published is announced after it returns. The announcement
    /// made here comes behind those, so none is left to drop the cut that the
    /// first read warms.
    ///
    /// # Panics
    /// Panics when a flush or read fails, or the two reads differ.
    async fn measured(
        &self,
        capture: &StatementCapture,
        execution: ExecutionId,
    ) -> (Value, Vec<(String, String)>) {
        self.server.flush_bifrost().await.expect("Scribe flushes");
        forget_read_cuts(&self.pool).await;
        let warm = self.detail(&self.editor, execution).await;
        let _ = (capture.take(), capture.take_submissions());
        let _ = capture.take_tenant_bindings();
        let detail = self
            .detail(&self.editor, execution)
            .instrument(tracing::info_span!("detail.request"))
            .await;
        assert_eq!(detail, warm);
        (detail, capture.take())
    }

    /// Store `written`, the last revisions before `chain`'s end, once more, and
    /// beside them losing successors of that end, more than one history may
    /// hold.
    ///
    /// # Panics
    /// Panics when a frame cannot be stored or read, or they are too few.
    async fn bury(&self, chain: &Chain, written: &[Candidate]) {
        expire_receipts(&self.server, &[HISTORY]).await;
        let again: Vec<_> = written.iter().flat_map(Candidate::frames).collect();
        self.store(&again).await;
        for loser in 0..12 {
            let lost = long(chain, &format!("lost-{loser}"), 3 * 1024 * 1024);
            self.store(&lost.frames().collect::<Vec<_>>()).await;
        }
        let read = self.history(chain.key().execution).await;
        let stored = read.frames(chain.selected().revision + 1).await;
        let bytes = stored.expect("the history reads").into_iter();
        let bytes: usize = bytes.map(|frame| frame.bytes.len()).sum();
        assert!(
            bytes as u64 > Extent::LIMIT.bytes,
            "only {bytes} are stored"
        );
    }

    /// The plan `jwt` is shown of the input of the execution of `key`, read
    /// from the public source by its identity and admission, run to its end.
    ///
    /// # Panics
    /// Panics when the source refuses or the plan is not text.
    async fn plan_input(&self, jwt: &str, key: &HistoryKey) -> String {
        let sql = format!(
            "EXPLAIN ANALYZE SELECT inputs FROM bifrost.verification.execution_inputs \
             WHERE execution_id = '{}' AND recorded_at = '{}'",
            key.execution,
            key.admission_at
                .to_rfc3339_opts(SecondsFormat::Micros, true),
        );
        let batches = self.sql(jwt, sql).await.expect("the source is read");
        let mut plan = String::new();
        for column in batches.iter().flat_map(RecordBatch::columns) {
            let text = arrow::compute::cast(column, &DataType::Utf8).expect("text");
            for line in text.as_string::<i32>().iter().flatten() {
                plan.push_str(line);
                plan.push('\n');
            }
        }
        plan
    }
}

/// How many files the scans of `plan` opened.
///
/// # Panics
/// Panics when no scan reports it as a number.
fn opened(plan: &str) -> usize {
    let counts = plan.split("files_opened=").skip(1).map(|rest| {
        let digits = rest.split(|next: char| !next.is_ascii_digit()).next();
        let count = digits.and_then(|digits| digits.parse::<usize>().ok());
        count.unwrap_or_else(|| panic!("an unreadable count: {plan}"))
    });
    let counts: Vec<_> = counts.collect();
    assert!(!counts.is_empty(), "no scan reports its files: {plan}");
    counts.iter().sum()
}

/// The queue row's pair arrives with the claim, so an attempt reads its
/// history in one Bifrost statement and no further queue read, whether it
/// holds its input alone or fifty revisions more.
///
/// A caller reading the public input source by the same identity and admission
/// is restricted to the same files, and to the input's revision.
///
/// # Panics
/// Panics when a claim needs another statement, does not resume from the last
/// revision, or either read does not restrict its scan to one execution of
/// one admission day, or opens a file of another day.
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
        site.cleared(execution).await;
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
            assert!(
                (1..=stored(key)).contains(&opened(plan)),
                "a read opens files of another admission day: {plan}"
            );
            assert!(plan.contains(&format!("output_rows={rows},")), "{plan}");
        }
        assert_eq!(plan.matches("SortExec").count(), 1, "{plan}");
        assert!(plan.contains("SortExec: expr=[sequence@1 DESC]"), "{plan}");

        for (role, permission) in [
            ("input_sql", Permission::bifrost_query_read()),
            ("input_executions", Permission::executions_read_any()),
        ] {
            let seeded = site.server.seed_role(role, &[permission]).await;
            seeded.expect("the role seeds");
        }
        let roles = ["input_sql", "input_executions"];
        let (_, reader) = user(&site.server, "input-reader", &roles).await;
        let plan = site.plan_input(&reader, &key).await;
        let scans: Vec<_> = plan
            .lines()
            .filter(|line| line.contains("DataSourceExec"))
            .collect();
        let predicate = |line: &str| {
            line.split_once("predicate:")
                .map(|(_, pushed)| pushed.to_owned())
        };
        let pushed: Vec<_> = scans.iter().filter_map(|scan| predicate(scan)).collect();
        assert!(
            pushed.len() == scans.len() && pushed.iter().all(|by| by.contains("execution_id@")),
            "a source is read past its execution: {plan}"
        );
        let histories: Vec<_> = scans
            .iter()
            .zip(&pushed)
            .filter(|(_, by)| by.contains("admission_at@") && by.contains("sequence@"))
            .collect();
        let [(history, _)] = histories[..] else {
            panic!("one scan of the history, by admission and revision: {plan}");
        };
        assert!(
            (1..=stored(&key)).contains(&opened(history)),
            "the source opens files of another admission day: {plan}"
        );
    }
    site.server.shutdown().await.expect("the server stops");
}

/// One detail read costs the same whether the execution recorded one more
/// revision or fifty, or repeated and losing frames past what one history may
/// hold are stored among them. While its end is not published, one Bifrost statement
/// and one queue read; once it is, one Bifrost statement and nothing of
/// PostgreSQL, with its queue row or without. The statement's scans of both
/// tables are restricted to the execution, and it returns each frame once.
///
/// # Panics
/// Panics when a read costs another statement at either size, returns other
/// detail once the end is published or the queue row is gone, or scans without
/// its restriction.
#[tokio::test(flavor = "multi_thread")]
async fn a_detail_costs_one_statement_whatever_its_history() {
    let capture = StatementCapture::installed(&["detail.request"]);
    let site = Site::start(agent_turn).await;
    for (revisions, buried) in [(1_i64, false), (50, false), (1, true)] {
        let execution = site.submit_to(&site.assertion).await;
        // The same capture sees a queue read, so an empty log below means
        // none ran.
        let _ = capture.take();
        let row = site
            .row(execution)
            .instrument(tracing::info_span!("detail.request"))
            .await;
        assert_eq!(capture.take().len(), 1, "the capture sees queue reads");
        let (chain, written) = site.grow(execution, row.selected(), revisions).await;
        if buried {
            site.bury(&chain, &written).await;
        }
        let worker = site.worker();
        worker.fault.withhold_after(EXECUTIONS, 0);
        let settled = site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
        let read = site.history(execution).await;

        let mut served = None;
        for state in ["live", "published", "retired"] {
            match state {
                "published" => assert!(site.restore(&worker.fault, 0).await > 0),
                "retired" => site.retire(execution).await,
                _ => {}
            }
            let (detail, mut statements) = site.measured(capture, execution).await;
            let at = format!("{state} at {revisions} revisions, buried: {buried}");
            let first = served.get_or_insert_with(|| detail.clone());
            assert_eq!(&detail, first, "{at}");
            assert_eq!(
                detail["outcome"]["evidence"]["answer"],
                serde_json::json!({"kind": "json", "value": 1}),
                "{at}: {detail}"
            );
            assert_eq!(capture.take_submissions(), 1, "{at}");
            let queries = usize::from(state == "live");
            assert_eq!(capture.take_tenant_bindings(), queries, "{at}");
            if state == "live" {
                // What opens and ends the one tenant-bound transaction.
                statements.retain(|(_, sql)| !sql.contains("set_config") && sql != "COMMIT");
            }
            assert_eq!(statements.len(), queries, "{at}: {statements:?}");
            let queue = |(_, sql): &(_, String)| sql.contains("wyrd.verification_queue");
            assert!(statements.iter().all(queue), "{at}: {statements:?}");
        }
        worker.stop().await;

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
    site.server.shutdown().await.expect("the server stops");
}
