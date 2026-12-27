//! What each public source shows of controlled private records.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::util::display::array_value_to_string;
use chrono::{DateTime, Utc};
use datafusion::catalog::{
    CatalogProvider as _, MemTable, MemoryCatalogProvider, MemorySchemaProvider,
    SchemaProvider as _, TableProvider,
};
use datafusion::prelude::SessionContext;
use datafusion::scalar::ScalarValue;
use serde_json::{Value, json};
use uuid::Uuid;
use vala_verify_history::{Admission, Candidate, Fact, Facts, Frame, HistoryKey, Pointer};
use wyrd_runtime::resources::ByteLedger;
use wyrd_runtime::{CardPermissionScope, Permission, PermissionScope};
use wyrd_spec::DataTenantId;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardName, ExecutionId, VerificationResultId};
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::Producer;
use wyrd_spec::verification::state::TerminalSelection;

use super::{PrivateTables, PublishedSource, is_private, private_tables};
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
        let card = |kind: &str, name: &str| json!({ "kind": kind, "name": name, "version": "1.0.0", "uid": Uuid::now_v7() });
        let admission: Admission = serde_json::from_value(json!({
            "identity": {
                "verifier": card("Verifier", "check"),
                "subject": card("Service", run.subject),
            },
            "inputs": { "answer": { "kind": "json", "value": marker } },
        }))
        .expect("an admission");
        Candidate::input(run.key, &admission, &self.ledger).expect("the input fits")
    }

    /// The revision after `before` selecting an outcome that holds `marker`,
    /// and its result.
    ///
    /// # Panics
    /// Panics when it cannot be offered.
    fn outcome(&self, before: &Candidate, marker: &str) -> (Candidate, VerificationResultId) {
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

    /// Record a direct winner of `subject` whose content holds `marker`.
    fn won(&mut self, subject: &'static str, marker: &str) -> ExecutionId {
        let run = self.run(subject, "direct");
        let input = self.input(run, marker);
        let (outcome, result) = self.outcome(&input, marker);
        self.keep(&[&input, &outcome]);
        self.end(run, 1, &input, outcome.pointer(), Some(result));
        run.key.execution
    }

    /// The four sources over the stored rows.
    ///
    /// # Panics
    /// Panics when a source cannot be registered.
    fn session(&self) -> SessionContext {
        let private = PrivateTables {
            tenant: self.tenant,
            providers: [
                table("executions", &self.executions),
                table("execution_history", &self.history),
            ],
        };
        let tables = MemorySchemaProvider::new();
        for name in SOURCES {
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

    let forked = store.run(VISIBLE, "submitted");
    let input = store.input(forked, "forked-content");
    let (sibling, _) = store.outcome(&input, "private-sibling");
    let (chosen, result) = store.outcome(&input, "forked-content");
    store.keep(&[&sibling, &input, &chosen]);
    store.version(forked, 1, "pending", Some(&input));
    store.end(forked, 2, &input, chosen.pointer(), Some(result));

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

/// Each source needs its own table grant where it is answered from the
/// private tables, which are never what a caller is asked to hold.
///
/// # Panics
/// Panics when a grant admits another source, or execution read admits one.
#[test]
fn each_source_needs_its_own_table_grant() {
    let tenant = DataTenantId::new_v7();
    let named = |table: TableRef, uid: u8| {
        let binding = TenantTableBinding::resolve((tenant, table)).expect("a binding");
        (binding, TableUid::from_bytes([uid; 16]))
    };
    let sources: Vec<_> = SOURCES
        .into_iter()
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
    for (granted, uid) in &sources {
        let grant = Permission::bifrost_query_read().at(granted.table_ref.permission_scope(uid));
        let context = context(&[grant, Permission::executions_read_any()]);
        for (asked, asked_uid) in &sources {
            let mut resolved = vec![(asked.clone(), *asked_uid)];
            resolved.extend(private.iter().cloned());
            let answer = authorize_resolved_tables(&context, &resolved);
            if asked == granted {
                answer.unwrap_or_else(|error| panic!("{}: {error}", asked.table_ref));
            } else {
                assert!(
                    matches!(answer, Err(BifrostError::QueryForbidden)),
                    "{} admits {}",
                    granted.table_ref,
                    asked.table_ref
                );
            }
        }
    }
}
