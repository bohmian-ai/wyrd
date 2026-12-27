//! What each public source shows of controlled private records.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::util::display::array_value_to_string;
use chrono::{DateTime, TimeDelta, Utc};
use datafusion::catalog::{
    CatalogProvider as _, MemTable, MemoryCatalogProvider, MemorySchemaProvider,
    SchemaProvider as _, TableProvider,
};
use datafusion::error::DataFusionError;
use datafusion::execution::SendableRecordBatchStream;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan as _, displayable};
use datafusion::prelude::{SessionConfig, SessionContext};
use datafusion::scalar::ScalarValue;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use uuid::Uuid;
use vala_verify_history::{
    Admission, Candidate, Fact, Facts, Frame, HistoryKey, Pointer, Source, Submitted,
};
use wyrd_runtime::resources::ByteLedger;
use wyrd_runtime::{AcceptedAuthority, CardPermissionScope, Permission, PermissionScope};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardName, ExecutionId, VerificationResultId};
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::Producer;
use wyrd_spec::verification::state::{AcceptedPublication, ControlRecord, TerminalSelection};

use super::{
    Place, PrivateTables, PublishedExec, PublishedSource, Version, is_private, private_tables,
};
use crate::catalog::{TableRef, TableUid, TenantTableBinding};
use crate::namespaces::BifrostNamespace;

use crate::oracle::tests::{payload_context, statement};
use crate::oracle::{AuthorizedQueryContext, Oracle, authorize_resolved_tables};
use crate::tables::builtin_table;

/// The public sources, by table name.
const SOURCES: [&str; 4] = [
    "execution_inputs",
    "execution_events",
    "execution_outputs",
    "results",
];

/// The subject a scoped reader may read, the only one whose version is a
/// number.
const VISIBLE: &str = "visible";

/// One stored row, by column; an absent column is null or its default.
type Row = Vec<(&'static str, ScalarValue)>;

/// A UTF-8 value.
fn text(value: impl std::fmt::Display) -> ScalarValue {
    ScalarValue::Utf8(Some(value.to_string()))
}

/// An instant.
fn instant(at: DateTime<Utc>) -> ScalarValue {
    ScalarValue::TimestampMicrosecond(Some(at.timestamp_micros()), Some("+00:00".into()))
}

/// The registered schema of verification table `name`.
///
/// # Panics
/// Panics when no such table is declared.
fn schema(name: &str) -> arrow::datatypes::SchemaRef {
    (builtin_table("verification", name)
        .expect("a declared table")
        .schema)()
}

/// `rows` as table `name`.
///
/// # Panics
/// Panics when a value does not fit its column.
fn table(name: &str, rows: &[Row]) -> Arc<dyn TableProvider> {
    let schema = schema(name);
    let columns = schema.fields().iter().map(|field| {
        let kind = field.data_type();
        let cells = rows.iter().map(|row| {
            let stored = row.iter().find(|(column, _)| column == field.name());
            match stored {
                Some((_, value)) => value.cast_to(kind).expect("the value fits"),
                None if field.is_nullable() => ScalarValue::try_from(kind).expect("a null"),
                None => ScalarValue::new_default(kind).expect("a default"),
            }
        });
        ScalarValue::iter_to_array(cells).expect("a column")
    });
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns.collect()).expect("a batch");
    Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("a table"))
}

/// The two private tables under construction.
struct Store {
    /// Whose they are.
    tenant: DataTenantId,
    /// Counts what candidates hold.
    ledger: ByteLedger,
    /// Published versions.
    executions: Vec<Row>,
    /// History frames.
    history: Vec<Row>,
}

/// One execution being recorded.
#[derive(Clone, Copy)]
struct Run {
    /// Its history.
    key: HistoryKey,
    /// The subject's name.
    subject: &'static str,
    /// How it entered.
    origin: &'static str,
}

impl Store {
    /// Nothing recorded.
    fn new() -> Self {
        Self {
            tenant: DataTenantId::new_v7(),
            ledger: ByteLedger::new(u64::MAX),
            executions: Vec::new(),
            history: Vec::new(),
        }
    }

    /// A new execution of `subject`.
    fn run(&self, subject: &'static str, origin: &'static str) -> Run {
        Run {
            key: HistoryKey {
                tenant: self.tenant,
                execution: ExecutionId::new_v7(),
                admission_at: DateTime::UNIX_EPOCH,
            },
            subject,
            origin,
        }
    }

    /// The input of `run`, holding `marker`.
    ///
    /// # Panics
    /// Panics when it cannot be offered.
    fn input(&self, run: Run, marker: &str) -> Candidate {
        self.admit(run, marker, None)
    }

    /// The input of `run`, holding `marker`, that `source` activated.
    ///
    /// # Panics
    /// Panics when it cannot be offered.
    fn admit(&self, run: Run, marker: &str, source: Option<Source>) -> Candidate {
        let card = |kind: &str, name: &str| json!({ "kind": kind, "name": name, "version": "1.0.0", "uid": Uuid::now_v7() });
        let mut admission: Admission = serde_json::from_value(json!({
            "identity": {
                "verifier": card("Verifier", "check"),
                "subject": card("Service", run.subject),
            },
            "inputs": { "answer": { "kind": "json", "value": marker } },
        }))
        .expect("an admission");
        admission.source = source;
        Candidate::input(run.key, &admission, &self.ledger).expect("the input fits")
    }

    /// The revision after `before` selecting an outcome that holds `marker`,
    /// and its result.
    ///
    /// # Panics
    /// Panics when it cannot be offered.
    fn outcome(
        &self,
        before: &Candidate,
        marker: impl Into<Value>,
    ) -> (Candidate, VerificationResultId) {
        let marker: Value = marker.into();
        let result_id = VerificationResultId::new_v7();
        let end = TerminalSelection {
            result_id,
            started_at: DateTime::UNIX_EPOCH,
            ended_at: DateTime::UNIX_EPOCH,
            outcome: serde_json::from_value(json!({
                "verdict": "passed",
                "requirements": [],
                "steps": [],
                "evidence": { "answer": { "kind": "json", "value": marker } },
            }))
            .expect("an outcome"),
        };
        let next = self.next(before, &Fact::Selected(Cow::Owned(end)));
        (next, result_id)
    }

    /// The revision after `before` recording `fact`.
    ///
    /// # Panics
    /// Panics when it cannot be offered.
    fn next(&self, before: &Candidate, fact: &Fact<'_>) -> Candidate {
        let mut facts = Facts::new(&self.ledger);
        assert!(facts.capture_if(fact, |_, _| true), "the fact fits");
        before.chain().next(facts).expect("the revision fits")
    }

    /// Store every frame of `revisions`.
    fn keep(&mut self, revisions: &[&Candidate]) {
        for frame in revisions.iter().flat_map(|revision| revision.frames()) {
            self.history.push(Self::frame(&frame));
        }
    }

    /// The row storing `frame`.
    fn frame(frame: &Frame<'_>) -> Row {
        let header = frame.header;
        let parent = |digest: fn(&vala_verify_history::Parent) -> String| {
            ScalarValue::Utf8(header.parent.as_ref().map(digest))
        };
        vec![
            ("execution_id", text(header.key.execution)),
            ("admission_at", instant(header.key.admission_at)),
            ("kind", text(header.parent.map_or("input", |_| "progress"))),
            ("format", i64::from(header.format).into()),
            ("sequence", header.pointer.revision.into()),
            ("digest", text(header.pointer.digest)),
            (
                "predecessor_digest",
                parent(|parent| parent.predecessor.to_string()),
            ),
            ("input_digest", parent(|parent| parent.input.to_string())),
            ("facts", i64::from(header.facts).into()),
            ("ordinal", i64::from(frame.ordinal).into()),
            ("frames", i64::from(frame.frames).into()),
            ("data", ScalarValue::LargeBinary(Some(frame.bytes.to_vec()))),
        ]
    }

    /// Publish `version` of `run` in `status`, once `input` is activated.
    fn version(&mut self, run: Run, version: i64, status: &str, input: Option<&Candidate>) {
        self.executions.push(vec![
            ("execution_id", text(run.key.execution)),
            ("admission_at", instant(run.key.admission_at)),
            ("lifecycle_version", version.into()),
            ("origin", text(run.origin)),
            ("status", text(status)),
            (
                "input_digest",
                ScalarValue::Utf8(input.map(|input| input.pointer().digest.to_string())),
            ),
            ("subject_kind", text("Service")),
            ("subject_name", text(run.subject)),
            (
                "subject_version",
                text(if run.subject == VISIBLE {
                    "7"
                } else {
                    "private"
                }),
            ),
            ("subject_card_uid", text(Uuid::nil())),
        ]);
    }

    /// Publish the end of `run` as `version`: at `selected`, with `result` or
    /// cancelled without one.
    fn end(
        &mut self,
        run: Run,
        version: i64,
        input: &Candidate,
        selected: Pointer,
        result: Option<VerificationResultId>,
    ) {
        let status = result.map_or("cancelled", |_| "completed");
        self.version(run, version, status, Some(input));
        let Some(row) = self.executions.last_mut() else {
            return;
        };
        row.push(("accepted_revision", selected.revision.into()));
        row.push(("accepted_digest", text(selected.digest)));
        row.push(("disposition", text(status)));
        if let Some(result) = result {
            row.push(("result_id", text(result)));
            row.push(("verdict", text("passed")));
            row.push(("started_at", instant(DateTime::UNIX_EPOCH)));
            row.push(("ended_at", instant(DateTime::UNIX_EPOCH)));
        } else {
            row.push(("error_code", text("WYRD_TEST_CANCELLED")));
            row.push(("error_message", text("cancelled")));
        }
    }

    /// Record `value` in `column` of the version published last.
    ///
    /// # Panics
    /// Panics when nothing was published.
    fn set(&mut self, column: &'static str, value: ScalarValue) {
        let row = self.executions.last_mut().expect("a published version");
        row.retain(|(name, _)| *name != column);
        row.push((column, value));
    }

    /// Record an execution that ended in `status`, with an error a reader
    /// could recognize, before its input was activated.
    fn refused(&mut self, status: &str) {
        let run = self.run(VISIBLE, "submitted");
        let input = self.input(run, "private-refused");
        self.keep(&[&input]);
        self.version(run, 1, "pending", None);
        self.version(run, 2, status, None);
        self.executions.last_mut().into_iter().for_each(|row| {
            row.push(("disposition", text(status)));
            row.push(("error_code", text("WYRD_TEST_REFUSED")));
            row.push(("error_message", text("private-refusal")));
        });
    }

    /// Record a direct winner of `subject` whose content holds `marker`.
    fn won(&mut self, subject: &'static str, marker: &str) -> ExecutionId {
        let run = self.run(subject, "direct");
        let input = self.input(run, marker);
        let (outcome, result) = self.outcome(&input, marker);
        self.keep(&[&input, &outcome]);
        self.end(run, 1, &input, outcome.pointer(), Some(result));
        run.key.execution
    }

    /// Record a queued winner that published a File and recorded what recovery
    /// alone needs, beside a sibling outcome that was never selected.
    ///
    /// # Panics
    /// Panics when a revision cannot be offered.
    fn forked(&mut self) -> Run {
        let forked = self.run(VISIBLE, "submitted");
        let input = self.input(forked, "forked-content");
        let (sibling, _) = self.outcome(&input, "private-sibling");
        let published = self.next(&input, &Fact::Published(Cow::Owned(publication())));
        let frozen = self.next(
            &published,
            &Fact::Control(Cow::Owned(ControlRecord::Items {
                step: TaskId::new("report").expect("id"),
                items: vec![json!("private-item")],
            })),
        );
        let turn = json!({ "content": "private-turn" });
        let turned = self.next(
            &frozen,
            &Fact::Turn {
                session: Cow::Borrowed("private-session"),
                turn: Cow::Owned(turn),
            },
        );
        let (chosen, result) = self.outcome(&turned, "forked-content");
        self.keep(&[&sibling, &input, &published, &frozen, &turned, &chosen]);
        self.version(forked, 1, "pending", Some(&input));
        self.end(forked, 2, &input, chosen.pointer(), Some(result));
        forked
    }

    /// The two private tables as stored: each frame repeats the parent its
    /// execution was first published under, as a writer stores it.
    fn private(&self) -> PrivateTables {
        let parent = |frame: &Row| {
            let published = self.executions.iter().find(|row| row[0] == frame[0]);
            let columns = published.into_iter().flatten();
            let repeated = ["subject_kind", "subject_name", "subject_card_uid"];
            columns
                .filter(|(name, _)| repeated.contains(name))
                .cloned()
                .collect::<Row>()
        };
        let history = self.history.iter();
        let history: Vec<Row> = history
            .map(|frame| [frame.clone(), parent(frame)].concat())
            .collect();
        PrivateTables {
            tenant: self.tenant,
            providers: [
                table("executions", &self.executions),
                table("execution_history", &history),
            ],
        }
    }

    /// The four sources, and the lifecycle a discovery reads, over the stored
    /// rows.
    ///
    /// # Panics
    /// Panics when a source cannot be registered.
    fn session(&self) -> SessionContext {
        let private = self.private();
        let tables = MemorySchemaProvider::new();
        for name in SOURCES.into_iter().chain(["executions"]) {
            let reference = TableRef::new(BifrostNamespace::Verification, name);
            let source = PublishedSource::of(&reference).expect("a public source");
            let published = private.publish(source, schema(name));
            tables
                .register_table(name.to_owned(), Arc::new(published))
                .expect("a source registers");
        }
        let catalog = MemoryCatalogProvider::new();
        catalog
            .register_schema("verification", Arc::new(tables))
            .expect("the schema registers");
        let session = SessionContext::new();
        session.register_catalog("bifrost", Arc::new(catalog));
        session
    }
}

/// Execution read of every subject.
fn everyone() -> AuthorizedQueryContext {
    payload_context(&[Permission::executions_read_any()])
}

/// Execution read of the [`VISIBLE`] Service alone.
///
/// # Panics
/// Panics when the static name is not a Card name.
fn scoped() -> AuthorizedQueryContext {
    let name = CardName::new(VISIBLE).expect("a Card name");
    let family = CardPermissionScope::family(CardKind::Service, name);
    payload_context(&[Permission::executions_read_any().at(PermissionScope::Card(family))])
}

/// The rows of `sql` as `context` reads them, each cell as text.
///
/// # Errors
/// Returns the execution error of the statement.
///
/// # Panics
/// Panics when it does not plan.
async fn read(
    session: &SessionContext,
    context: &AuthorizedQueryContext,
    sql: &str,
) -> datafusion::error::Result<Vec<Vec<String>>> {
    let plan = Oracle::plan_logical(session, context, &statement(sql), &[], None)
        .await
        .unwrap_or_else(|error| panic!("{sql} plans: {error}"));
    let batches = session.execute_logical_plan(plan).await?.collect().await?;
    let cell = |column: &arrow::array::ArrayRef, row| match column.data_type() {
        arrow::datatypes::DataType::Struct(_) => {
            wyrd_queue::variant::variant_cell_to_json(column, row)
                .expect("a Variant")
                .to_string()
        }
        _ => array_value_to_string(column, row).expect("a cell"),
    };
    Ok(batches
        .iter()
        .flat_map(|batch| (0..batch.num_rows()).map(move |row| (batch, row)))
        .map(|(batch, row)| {
            let columns = batch.columns().iter();
            columns.map(|column| cell(column, row)).collect()
        })
        .collect())
}

/// An accepted File publication whose custody is recognizably private.
///
/// # Panics
/// Panics when it is not a publication.
fn publication() -> AcceptedPublication {
    let digest = "a".repeat(64);
    serde_json::from_value(json!({
        "sequence": 1,
        "publication": {
            "name": "report",
            "producer": Producer::plain(&TaskId::new("report").expect("id"), 1),
            "kind": "file",
            "manifest": {
                "files": [{ "path": "report.txt", "size_bytes": 3, "sha256": digest }],
                "directories": [],
            },
        },
        "call_id": "private-call",
        "arguments": "b".repeat(64),
        "objects": [{
            "storage_path": "tenants/private-custody/report.txt",
            "size_bytes": 3,
            "sha256": "private-digest",
            "created_at": DateTime::UNIX_EPOCH,
        }],
        "retained_bytes": 3,
    }))
    .expect("a publication")
}

/// The executions `source` shows a reader of every subject, in order.
///
/// # Panics
/// Panics when the source cannot be read.
async fn shown(session: &SessionContext, source: &str) -> Vec<String> {
    let sql = format!("SELECT DISTINCT execution_id FROM bifrost.verification.{source}");
    let rows = read(session, &everyone(), &sql).await.expect("reads");
    let mut shown = rows.concat();
    shown.sort_unstable();
    shown
}

/// Frames stored under another admission than the published one are no part
/// of the execution's history, and versions that retain two authorization
/// parents publish nothing to a reader of either.
///
/// # Panics
/// Panics when misplaced content or an execution with two parents is shown.
#[tokio::test]
async fn misplaced_frames_and_conflicting_parents_publish_nothing() {
    let mut store = Store::new();
    let sound = store.won(VISIBLE, "sound");

    let misplaced = store.run(VISIBLE, "submitted");
    let mut elsewhere = misplaced;
    elsewhere.key.admission_at += TimeDelta::days(1);
    let input = store.input(elsewhere, "misplaced");
    let (outcome, result) = store.outcome(&input, "misplaced");
    store.keep(&[&input, &outcome]);
    store.end(misplaced, 1, &input, outcome.pointer(), Some(result));

    // The same end twice, recorded for two subjects.
    let torn = store.run(VISIBLE, "submitted");
    let input = store.input(torn, "torn");
    let (outcome, result) = store.outcome(&input, "torn");
    store.keep(&[&input, &outcome]);
    store.end(torn, 1, &input, outcome.pointer(), Some(result));
    let mut other = torn;
    other.subject = "hidden";
    store.end(other, 1, &input, outcome.pointer(), Some(result));

    let session = store.session();
    let (sound, misplaced) = (sound.to_string(), misplaced.key.execution.to_string());
    for source in ["execution_inputs", "execution_events", "execution_outputs"] {
        let shown = shown(&session, source).await;
        assert_eq!(shown, [sound.as_str()], "{source}");
    }
    let results = shown(&session, "results").await;
    assert_eq!(results, [sound, misplaced], "a summary needs no history");
}

/// A keyed submission's activation keeps its key, request digest and accepted
/// authority beside its routes, and its admission instant filters it.
///
/// # Panics
/// Panics when a field is lost, or the filter keeps the wrong rows.
#[tokio::test]
async fn a_submission_shows_the_activation_it_was_accepted_with() {
    let mut store = Store::new();
    let run = store.run(VISIBLE, "submitted");
    let principal = payload_context(&[]).principal;
    let authority = AcceptedAuthority::new(&principal, &[]).expect("an authority");
    let submitted = Submitted {
        idempotency_key: Some("nightly-7".to_owned()),
        request_sha256: Some(Sha256Hex::from([7; 32])),
        authority: authority.clone(),
    };
    let source = Source::Submission(Box::new(submitted));
    let input = store.admit(run, "answer", Some(source));
    store.keep(&[&input]);
    store.version(run, 1, "pending", Some(&input));

    let session = store.session();
    let sql = |condition: &str| {
        format!(
            "SELECT inputs, activation, queue_execution \
             FROM bifrost.verification.execution_inputs WHERE recorded_at {condition}"
        )
    };
    let at = sql("= TIMESTAMP '1970-01-01T00:00:00Z'");
    let rows = read(&session, &everyone(), &at).await.expect("reads");
    assert_eq!(rows.len(), 1);
    let value = |cell: &str| serde_json::from_str::<Value>(cell).expect("JSON");
    assert_eq!(
        value(&rows[0][0]),
        json!({ "answer": { "kind": "json", "value": "answer" } })
    );
    assert_eq!(
        value(&rows[0][1]),
        json!({
            "route_overrides": {},
            "idempotency_key": "nightly-7",
            "request_sha256": "07".repeat(32),
            "authority": authority,
        })
    );
    assert_eq!(rows[0][2], "true");
    let later = sql("> TIMESTAMP '1970-01-01T00:00:00Z'");
    let rows = read(&session, &everyone(), &later).await.expect("reads");
    assert_eq!(rows, Vec::<Vec<String>>::new());
}

/// The stream of source `name` over `store`, and the pool of `limit` bytes it
/// takes its memory from.
///
/// # Panics
/// Panics when `name` is no source or its read does not start.
async fn pooled(
    store: &Store,
    name: &str,
    limit: usize,
) -> (SendableRecordBatchStream, Arc<dyn MemoryPool>) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("a runtime");
    let session = SessionContext::new_with_config_rt(SessionConfig::new(), runtime);
    let state = session.state();
    let private = store.private();
    // Stored in order already, so no sort shares the pool.
    let mut inputs = Vec::new();
    for provider in &private.providers {
        let input = provider.scan(&state, None, &[], None).await;
        inputs.push(input.expect("a scan"));
    }
    let source = PublishedSource::of(&TableRef::new(BifrostNamespace::Verification, name));
    let source = source.expect("a public source");
    let exec =
        PublishedExec::new(source, private.tenant, schema(name), None, inputs).expect("a plan");
    let stream = exec.execute(0, session.task_ctx()).expect("a stream");
    (stream, pool)
}

/// A read takes what it holds from the query's memory pool: one that cannot
/// hold an execution is refused, decoding included, and nothing stays taken
/// after a refusal or a reader that stops early.
///
/// # Panics
/// Panics when a read outgrows its pool or leaks from it.
#[tokio::test]
async fn a_read_takes_and_returns_the_pools_memory() {
    let mut store = Store::new();
    let run = store.run(VISIBLE, "direct");
    let input = store.input(run, "small");
    // Small integers decode into many times their encoded bytes.
    let (outcome, result) = store.outcome(&input, vec![1; 100_000]);
    store.keep(&[&outcome, &input]);
    store.end(run, 1, &input, outcome.pointer(), Some(result));
    let encoded: usize = outcome.frames().map(|frame| frame.bytes.len()).sum();

    let read = |limit| pooled(&store, "execution_outputs", limit);
    let (mut stream, pool) = read(usize::MAX).await;
    let batch = stream.next().await.expect("a batch").expect("reads");
    assert_eq!(batch.num_rows(), 1);
    assert!(pool.reserved() > 0, "a read holds what it emitted");
    drop(stream);
    assert_eq!(pool.reserved(), 0, "a reader that stopped returns it");

    // Too little for the stored rows, then for all but what they decode into.
    for limit in [encoded / 2, 8 * encoded] {
        let (mut stream, pool) = read(limit).await;
        let refused = stream.next().await.expect("an answer").err();
        assert!(
            matches!(refused, Some(DataFusionError::ResourcesExhausted(_))),
            "{limit}: {refused:?}"
        );
        drop(stream);
        assert_eq!(pool.reserved(), 0, "{limit}");
    }
}

/// What grouping one execution's versions holds is taken from the pool before
/// it is allocated: a pool holding the stored rows but not every version read
/// from them refuses the read, and everything returns to it whether a read
/// finishes, is refused or finds a contradiction in the last version.
///
/// # Panics
/// Panics when versions outgrow the pool, or a read leaks from it.
#[tokio::test]
async fn many_versions_take_and_return_the_pools_memory() {
    let versions = 2_000_i64;
    let mut store = Store::new();
    let run = store.run(VISIBLE, "submitted");
    let input = store.input(run, "small");
    let (outcome, result) = store.outcome(&input, "small");
    store.keep(&[&outcome, &input]);
    for version in 1..versions {
        store.version(run, version, "running", Some(&input));
    }
    store.end(run, versions, &input, outcome.pointer(), Some(result));

    // Only what the versions hold is left out of this limit.
    let (stored, history) = {
        let session = SessionContext::new();
        let mut sizes = Vec::new();
        for provider in store.private().providers {
            let rows = session.read_table(provider).expect("a table");
            let rows = rows.collect().await.expect("reads");
            let bytes = rows.iter().map(RecordBatch::get_array_memory_size);
            sizes.push(bytes.sum::<usize>());
        }
        (sizes[0], sizes[1])
    };
    let held = usize::try_from(versions).expect("a count") * size_of::<(Version, Place)>();
    for source in ["results", "execution_events"] {
        let (stream, pool) = pooled(&store, source, usize::MAX).await;
        let batches: Vec<_> = stream.collect().await;
        let rows = batches.iter().flatten().map(RecordBatch::num_rows);
        // A status for each version and one checkpoint.
        let expected = if source == "results" { 1 } else { 2_001 };
        assert_eq!(rows.sum::<usize>(), expected, "{source}");
        drop(batches);
        assert_eq!(pool.reserved(), 0, "{source} returns it once read");

        let limit = stored + history + held - 1;
        let (mut stream, pool) = pooled(&store, source, limit).await;
        let refused = stream.next().await.expect("an answer").err();
        assert!(
            matches!(refused, Some(DataFusionError::ResourcesExhausted(_))),
            "{source}: {refused:?}"
        );
        drop(stream);
        assert_eq!(pool.reserved(), 0, "{source} returns it once refused");
    }

    let (_, other) = store.outcome(&input, "small");
    store.end(run, versions + 1, &input, outcome.pointer(), Some(other));
    let (mut stream, pool) = pooled(&store, "results", usize::MAX).await;
    assert!(stream.next().await.is_none(), "two ends publish nothing");
    assert_eq!(pool.reserved(), 0, "a contradiction returns it");
}

/// Each source shows an execution only from the point its records allow, and
/// nothing private from any other revision.
///
/// # Panics
/// Panics when a source shows an execution too early, too late, or with the
/// content of a revision that was not selected.
#[tokio::test]
async fn each_source_follows_the_published_selection() {
    let mut store = Store::new();
    let direct = store.won(VISIBLE, "direct-content");

    let running = store.run(VISIBLE, "submitted");
    let input = store.input(running, "running-input");
    let private = store.next(
        &input,
        &Fact::Began {
            sequence: 1,
            producer: Cow::Owned(Producer::plain(&TaskId::new("private").expect("id"), 1)),
        },
    );
    store.keep(&[&input, &private]);
    store.version(running, 1, "pending", Some(&input));
    store.version(running, 2, "running", Some(&input));

    let unactivated = store.run(VISIBLE, "submitted");
    let input = store.input(unactivated, "private-input");
    store.keep(&[&input]);
    store.version(unactivated, 1, "pending", None);
    // Shown by no source, as below.
    for status in ["cancelled", "errored"] {
        store.refused(status);
    }

    let forked = store.forked();
    let lost = store.run(VISIBLE, "submitted");
    let input = store.input(lost, "lost-input");
    let (outcome, _) = store.outcome(&input, "private-loser");
    store.keep(&[&input, &outcome]);
    store.end(lost, 1, &input, outcome.pointer(), None);

    let conflicting = store.run(VISIBLE, "submitted");
    let input = store.input(conflicting, "private-conflict");
    let (one, first) = store.outcome(&input, "private-conflict");
    let (other, second) = store.outcome(&input, "private-conflict");
    store.keep(&[&input, &one, &other]);
    store.end(conflicting, 1, &input, one.pointer(), Some(first));
    store.end(conflicting, 1, &input, other.pointer(), Some(second));

    let incomplete = store.run(VISIBLE, "submitted");
    let input = store.input(incomplete, "incomplete-input");
    let (missing, result) = store.outcome(&input, "private-missing");
    store.keep(&[&input]);
    store.end(incomplete, 1, &input, missing.pointer(), Some(result));

    let session = store.session();
    let [running, forked, lost, conflicting, incomplete] =
        [running, forked, lost, conflicting, incomplete].map(|run| run.key.execution);
    let shown: [&[ExecutionId]; 4] = [
        &[direct, running, forked, lost, incomplete],
        &[direct, forked, lost],
        &[direct, forked],
        &[direct, forked, incomplete],
    ];
    let mut content = String::new();
    for (source, shown) in SOURCES.into_iter().zip(shown) {
        let sql = format!("SELECT * FROM bifrost.verification.{source}");
        let rows = read(&session, &everyone(), &sql).await.expect("reads");
        let place = schema(source).index_of("execution_id").expect("a column");
        let found: BTreeSet<_> = rows.iter().map(|row| row[place].clone()).collect();
        let shown: BTreeSet<_> = shown.iter().map(ToString::to_string).collect();
        assert_eq!(found, shown, "{source}");
        if source != "execution_events" {
            assert_eq!(rows.len(), shown.len(), "{source} has one row for each");
        }
        content.extend(rows.into_iter().flatten());
    }
    assert!(!content.contains("private"), "{content}");
    for marker in [
        "direct-content",
        "running-input",
        "forked-content",
        "lost-input",
    ] {
        assert!(content.contains(marker), "{marker}: {content}");
    }

    // A filter favouring one of two contradicting ends does not publish it.
    let sql = format!(
        "SELECT execution_id FROM bifrost.verification.results \
         WHERE execution_id = '{conflicting}' AND result_id = '{first}'"
    );
    let rows = read(&session, &everyone(), &sql).await.expect("reads");
    assert_eq!(rows, Vec::<Vec<String>>::new());

    // The outcome is execution_outputs' alone.
    let sql = "SELECT value FROM bifrost.verification.execution_events";
    let events = read(&session, &everyone(), sql).await.expect("reads");
    let events = events.concat().concat();
    assert!(!events.contains("content"), "{events}");
    assert!(events.contains("result_id"), "{events}");
    // An accepted File shows what public reads return of it. Where its bytes
    // are kept, like everything recovery alone needs, is in no source above.
    for public in ["report.txt", &"a".repeat(64)] {
        assert!(events.contains(public), "{public}: {events}");
    }
    let sql = format!(
        "SELECT output FROM bifrost.verification.execution_outputs \
         WHERE execution_id = '{forked}'"
    );
    let rows = read(&session, &everyone(), &sql).await.expect("reads");
    let output: Value = serde_json::from_str(&rows[0][0]).expect("the output is JSON");
    assert_eq!(
        output,
        json!({
            "requirements": [],
            "steps": [],
            "evidence": { "answer": { "kind": "json", "value": "forked-content" } },
        })
    );
}

/// A scoped reader's expressions, joins, counts and pages see only the rows
/// it may read.
///
/// # Panics
/// Panics when a hidden row changes what the reader gets.
#[tokio::test]
async fn hidden_rows_reach_no_expression_join_count_or_page() {
    let mut store = Store::new();
    // Hidden identities sort on both sides of the visible ones.
    let first = store.won("hidden", "private");
    let mut visible = [store.won(VISIBLE, "a"), store.won(VISIBLE, "b")];
    let last = store.won("hidden", "private");
    visible.sort_by_key(ToString::to_string);
    let session = store.session();

    for source in SOURCES {
        let from = format!("bifrost.verification.{source}");
        let each = if source == "execution_events" { 2 } else { 1 };
        let count = format!("SELECT count(*) FROM {from}");
        let all = read(&session, &everyone(), &count).await.expect("counts");
        assert_eq!(all, [[(4 * each).to_string()]], "{source} holds them all");
        let some = read(&session, &scoped(), &count).await.expect("counts");
        assert_eq!(some, [[(2 * each).to_string()]], "{source}");

        // A hidden subject's version is not a number, so evaluating either
        // expression on its rows fails the statement.
        for sql in [
            format!("SELECT DISTINCT CAST(subject_version AS BIGINT) FROM {from}"),
            format!(
                "SELECT DISTINCT subject_version FROM {from} \
                 WHERE CAST(subject_version AS BIGINT) = 7"
            ),
        ] {
            let control = read(&session, &everyone(), &sql).await;
            assert!(control.is_err(), "{sql}: {control:?}");
            let rows = read(&session, &scoped(), &sql).await.expect("reads");
            assert_eq!(rows, [["7"]], "{sql}");
        }

        let page = format!(
            "SELECT DISTINCT execution_id FROM {from} ORDER BY execution_id LIMIT 1 OFFSET "
        );
        for (offset, expected) in [(0, Some(visible[0])), (1, Some(visible[1])), (2, None)] {
            let sql = format!("{page}{offset}");
            let rows = read(&session, &scoped(), &sql).await.expect("pages");
            let expected: Vec<_> = expected.iter().map(|id| vec![id.to_string()]).collect();
            assert_eq!(rows, expected, "{sql}");
        }

        let join = format!(
            "SELECT count(*) FROM (VALUES ('{first}'), ('{last}'), ('{}')) AS named(id) \
             JOIN {from} ON execution_id = named.id",
            visible[0]
        );
        let rows = read(&session, &scoped(), &join).await.expect("joins");
        assert_eq!(rows, [[each.to_string()]], "{source} joined");
    }
}

/// Everything published of `subject` around the midnight that starts
/// `day`, in the order a slow writer stores it: newest version first, each
/// admission after its end, and one of them twice.
///
/// Returns the execution admitted a second before midnight that ended a second
/// after it, then the one admitted at midnight that still runs. Beside them
/// lie an execution without an input and one with two contradicting ends, the
/// first of them before midnight; the ID of that end comes last.
fn around_midnight(
    store: &mut Store,
    subject: &'static str,
    day: DateTime<Utc>,
    binding: &str,
) -> (ExecutionId, ExecutionId, VerificationResultId) {
    let (before, after) = (day - TimeDelta::seconds(1), day + TimeDelta::seconds(1));
    let admitted = |store: &Store, at| {
        let mut run = store.run(subject, "submitted");
        run.key.admission_at = at;
        run
    };

    let crossing = admitted(store, before);
    let input = store.input(crossing, "crossing");
    let (outcome, result) = store.outcome(&input, "crossing");
    store.keep(&[&outcome, &input]);
    for _ in 0..2 {
        store.end(crossing, 3, &input, outcome.pointer(), Some(result));
        store.set("ended_at", instant(after));
        store.set("binding_id", text(binding));
    }
    for (version, status) in [(1, "pending"), (2, "running")] {
        store.version(crossing, version, status, Some(&input));
        store.set("binding_id", text(binding));
    }

    let running = admitted(store, day);
    let input = store.input(running, "running");
    store.keep(&[&input]);
    for (version, status) in [(2, "running"), (1, "pending")] {
        store.version(running, version, status, Some(&input));
        store.set("binding_id", text(binding));
    }

    let unactivated = admitted(store, day);
    store.version(unactivated, 1, "pending", None);
    store.set("binding_id", text(binding));

    let torn = admitted(store, before);
    let input = store.input(torn, "torn");
    let (outcome, first) = store.outcome(&input, "torn");
    let (_, second) = store.outcome(&input, "torn");
    for (result, at) in [(first, before), (second, after)] {
        store.end(torn, 2, &input, outcome.pointer(), Some(result));
        store.set("ended_at", instant(at));
        store.set("binding_id", text(binding));
    }
    (crossing.key.execution, running.key.execution, first)
}

/// A discovery sees each execution once, at its greatest version, whatever
/// order its versions were stored in and whichever side of midnight it was
/// admitted or ended on. A window over completion keeps one admitted the day
/// before, and no filter shows a scoped reader another subject or anyone one
/// of two contradicting ends.
///
/// # Panics
/// Panics when a read repeats, loses or misorders an execution, or shows an
/// earlier version, a contradiction or a hidden subject.
#[tokio::test]
async fn a_discovery_finds_current_versions_across_midnight() {
    let day = DateTime::from_timestamp(1_700_006_400, 0).expect("a midnight");
    let mut store = Store::new();
    let (crossing, running, torn) = around_midnight(&mut store, VISIBLE, day, "bound");
    let hidden = around_midnight(&mut store, "hidden", day, "bound");
    let session = store.session();

    let at = |at: DateTime<Utc>| format!("TIMESTAMP '{}'", at.to_rfc3339());
    let (yesterday, today) = (day - TimeDelta::days(1), day);
    let tomorrow = day + TimeDelta::days(1);
    let between =
        |column: &str, from, to| format!("{column} >= {} AND {column} < {}", at(from), at(to));
    let all: &[(ExecutionId, &str)] = &[(running, "running"), (crossing, "completed")];
    let (late, early) = all.split_at(1);
    for (table, condition, expected) in [
        ("executions", "true".to_owned(), all),
        (
            "executions",
            between("admission_at", yesterday, tomorrow),
            all,
        ),
        ("executions", between("admission_at", today, tomorrow), late),
        (
            "executions",
            between("admission_at", yesterday, today),
            early,
        ),
        ("executions", between("ended_at", today, tomorrow), early),
        ("executions", between("ended_at", yesterday, today), &[]),
        ("executions", "binding_id = 'bound'".to_owned(), all),
        ("executions", "binding_id = 'other'".to_owned(), &[]),
        ("executions", format!("result_id = '{torn}'"), &[]),
        ("executions", format!("execution_id = '{running}'"), late),
        ("results", between("ended_at", today, tomorrow), early),
        ("results", between("ended_at", yesterday, today), &[]),
    ] {
        let (status, order) = match table {
            "results" => ("execution_status", "ended_at"),
            _ => ("status", "admission_at"),
        };
        let sql = format!(
            "SELECT execution_id, {status} FROM bifrost.verification.{table} \
             WHERE {condition} ORDER BY {order} DESC, execution_id"
        );
        let expected: Vec<_> = expected
            .iter()
            .map(|(execution, status)| vec![execution.to_string(), (*status).to_owned()])
            .collect();
        let rows = read(&session, &scoped(), &sql).await.expect("reads");
        assert_eq!(rows, expected, "{sql}");

        let mut rows = read(&session, &everyone(), &sql).await.expect("reads");
        let others = [hidden.0, hidden.1].map(|execution| execution.to_string());
        rows.retain(|row| !others.contains(&row[0]));
        assert_eq!(rows, expected, "everyone: {sql}");
    }

    let sql = "SELECT lifecycle_version FROM bifrost.verification.executions \
               ORDER BY lifecycle_version";
    let rows = read(&session, &scoped(), sql).await.expect("reads");
    assert_eq!(rows, [["2"], ["3"]], "each at its greatest version");
}

/// The bounds of a discovery reach the stored rows for a reader of one
/// subject as they do for a reader of all: an admission window filters every
/// scan, and one over completion first names the executions it holds.
///
/// # Panics
/// Panics when a window is evaluated only above the versions of every
/// execution.
#[tokio::test]
async fn a_window_narrows_the_stored_versions_for_every_reader() {
    let mut store = Store::new();
    let day = DateTime::from_timestamp(1_700_006_400, 0).expect("a midnight");
    around_midnight(&mut store, VISIBLE, day, "bound");
    let session = store.session();
    for context in [everyone(), scoped()] {
        for (column, sought) in [("admission_at", false), ("ended_at", true)] {
            let sql = format!(
                "SELECT execution_id FROM bifrost.verification.executions \
                 WHERE {column} >= TIMESTAMP '2023-11-15T00:00:00Z' \
                   AND {column} < TIMESTAMP '2023-11-16T00:00:00Z'"
            );
            let plan = Oracle::plan_logical(&session, &context, &statement(&sql), &[], None)
                .await
                .expect("plans");
            let plan = session
                .state()
                .create_physical_plan(&plan)
                .await
                .expect("a physical plan");
            let plan = displayable(plan.as_ref()).indent(false).to_string();
            let (_, stored) = plan.split_once("PublishedExec").expect("the source");
            for bound in [" >= ", " < "] {
                let bound = format!("{column}{bound}");
                assert!(
                    stored.lines().any(|line| {
                        line.contains("FilterExec")
                            && line
                                .replace(char::is_numeric, "")
                                .replace('@', "")
                                .contains(&bound)
                    }),
                    "{bound}: {plan}"
                );
            }
            assert_eq!(stored.contains("join_type=RightSemi"), sought, "{plan}");
        }
    }
}

/// Each source, and each independent table beside them, needs its own table
/// grant where the sources are answered from the private tables, which are
/// never what a caller is asked to hold. A statement Wyrd wrote to discover
/// executions needs execution read alone, and that it does need.
///
/// # Panics
/// Panics when a grant admits another table, alone or joined, execution read
/// admits one, or a discovery is refused with execution read or admitted
/// without it.
#[test]
fn each_source_needs_its_own_table_grant() {
    let tenant = DataTenantId::new_v7();
    let named = |table: TableRef, uid: u8| {
        let binding = TenantTableBinding::resolve((tenant, table)).expect("a binding");
        (binding, TableUid::from_bytes([uid; 16]))
    };
    let tables: Vec<_> = SOURCES
        .into_iter()
        .chain(["evidence", "approvals"])
        .zip(1..)
        .map(|(name, uid)| named(TableRef::new(BifrostNamespace::Verification, name), uid))
        .collect();
    let private = private_tables().map(|table| {
        assert!(is_private(&table));
        named(table, 9)
    });
    let context = |granted: &[Permission]| {
        let mut context = payload_context(granted);
        context.principal.tenant_id = tenant;
        context.data_tenant_id = tenant;
        context
    };
    // A source brings the private tables with it; the others stand alone.
    let resolve = |asked: &[&(TenantTableBinding, TableUid)]| {
        let mut resolved: Vec<_> = asked.iter().copied().cloned().collect();
        if asked
            .iter()
            .any(|(asked, _)| PublishedSource::of(&asked.table_ref).is_some())
        {
            resolved.extend(private.iter().cloned());
        }
        resolved
    };
    let parent = Permission::executions_read_any();
    for granted in &tables {
        let (binding, uid) = granted;
        let grant = Permission::bifrost_query_read().at(binding.table_ref.permission_scope(uid));
        let both = context(&[grant, parent.clone()]);
        authorize_resolved_tables(&both, &resolve(&[granted]), true)
            .unwrap_or_else(|error| panic!("{}: {error}", binding.table_ref));
        let refused = |context: &AuthorizedQueryContext, asked: &[_]| {
            matches!(
                authorize_resolved_tables(context, &resolve(asked), true),
                Err(BifrostError::QueryForbidden)
            )
        };
        let reader = context(std::slice::from_ref(&parent));
        assert!(refused(&reader, &[granted]), "{} alone", binding.table_ref);
        let discovery = reader.clone().discovering(true);
        authorize_resolved_tables(&discovery, &resolve(&[granted]), true)
            .unwrap_or_else(|error| panic!("discovery of {}: {error}", binding.table_ref));
        let stranger = context(&[]).discovering(true);
        assert!(refused(&stranger, &[granted]), "{}", binding.table_ref);
        for other in tables.iter().filter(|other| *other != granted) {
            let name = &other.0.table_ref;
            assert!(
                refused(&both, &[other]),
                "{} admits {name}",
                binding.table_ref
            );
            assert!(
                refused(&both, &[granted, other]),
                "{} admits a join with {name}",
                binding.table_ref
            );
        }
        // An ordinary store still admits every one of them by the parent.
        authorize_resolved_tables(&reader, std::slice::from_ref(granted), false)
            .unwrap_or_else(|error| panic!("{}: {error}", binding.table_ref));
    }
}
