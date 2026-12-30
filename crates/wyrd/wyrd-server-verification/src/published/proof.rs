//! Whether settled jobs are published well enough to do without.
//!
//! A job may leave the queue only once the published reader would answer for
//! it alone, with exactly what its row still says. [`PublishedReader::proven`]
//! validates each job's records as that reader does, folds the whole history
//! its row selects, and compares what the two make with what was published.

use std::sync::OnceLock;

use arrow::array::RecordBatch;
use bifrost_oracle::oracle::verification::{FrameRows, LifecycleRows};
use chrono::SubsecRound as _;
use vala_verify::StateError;
use vala_verify_history::{HistoryKey, Lifecycle};
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_bifrost::TABLE_NOT_FOUND;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_sql::queries::verifier_executions::{PendingLifecycle, PublishedLifecycle};

use super::{Folding, PublishedReader, Said, selecting};
use crate::drift::ObservationWindow;
use crate::history::{Window, held, pointer, undecoded};
use crate::runner::committed;

impl PublishedReader<'_> {
    /// Which of `jobs`, settled and ordered by execution, are published whole:
    /// under the row's tenant, execution, admission and trusted parent, in its
    /// terminal version, with the outcome and complete history that version
    /// selects. All are read in one statement, one history in memory at a
    /// time.
    ///
    /// A job whose records are missing, unreadable, or contradict it or each
    /// other is logged and left out, and changes nothing for the others.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when the read or a history does not fit in
    /// memory now, and [`StateError::Unavailable`] when the read fails. Neither
    /// says anything of any job.
    pub(crate) async fn proven(
        &self,
        jobs: &[&PendingLifecycle],
    ) -> Result<Vec<PublishedLifecycle>, StateError> {
        // Declared before the query, so its buffers are gone first.
        let mut window = Window::open(self.ledger)?;
        let mut proofs = Proofs::new(self.tenant, jobs, self.ledger);
        let refusal = OnceLock::new();
        let refuse = |error: StateError| {
            let public = WyrdError::internal(error.to_string());
            let _ = refusal.set(error);
            public
        };
        let read = self.query.run_paced(
            statement(jobs),
            |encoded| window.admit(encoded).map_err(refuse),
            |batch| {
                let taken = proofs.take(&batch).map_err(refuse);
                async move {
                    // Folding is CPU work on the task that renews leases.
                    tokio::task::yield_now().await;
                    taken
                }
            },
        );
        let read = read.await;
        if let Some(refused) = refusal.into_inner() {
            return Err(refused);
        }
        match read {
            Ok(_) => proofs.finish(),
            // A tenant that never recorded an execution published none.
            Err(error) if error.code() == TABLE_NOT_FOUND => Ok(Vec::new()),
            Err(error) => {
                let too_large = [
                    BifrostError::QueryResourcesExhausted,
                    BifrostError::QueryMemoryRequestTooLarge,
                ];
                Err(
                    if too_large.iter().any(|large| large.code() == error.code()) {
                        StateError::Busy
                    } else {
                        StateError::Unavailable(error.to_string())
                    },
                )
            }
        }
    }
}

/// The one statement reading every published version of each of `jobs` and
/// then every stored frame of it, one execution after another.
///
/// The range the ordered identities span prunes stored files. It is not
/// narrowed by admission, so records of another admission are seen to
/// contradict the job rather than missed.
fn statement(jobs: &[&PendingLifecycle]) -> BifrostQueryRequest {
    let ids: Vec<_> = jobs
        .iter()
        .map(|job| ObservationWindow::text(&job.execution_id.to_string()))
        .collect();
    let none = String::new();
    selecting(
        &format!(
            "execution_id >= {} AND execution_id <= {} AND execution_id IN ({})",
            ids.first().unwrap_or(&none),
            ids.last().unwrap_or(&none),
            ids.join(", ")
        ),
        "execution_id, part, sequence DESC, at",
    )
}

/// The proofs of one page of jobs, whose rows arrive one execution at a time.
struct Proofs<'p> {
    /// The tenant read.
    tenant: DataTenantId,
    /// The jobs, ordered by execution.
    jobs: &'p [&'p PendingLifecycle],
    /// Charged for every frame before it is copied.
    ledger: &'p ByteLedger,
    /// The job whose rows are arriving.
    current: Option<Proof<'p>>,
    /// Those proven so far.
    proven: Vec<PublishedLifecycle>,
}

impl<'p> Proofs<'p> {
    /// Nothing taken yet for `jobs` of `tenant`.
    const fn new(
        tenant: DataTenantId,
        jobs: &'p [&'p PendingLifecycle],
        ledger: &'p ByteLedger,
    ) -> Self {
        Self {
            tenant,
            jobs,
            ledger,
            current: None,
            proven: Vec::new(),
        }
    }

    /// Take the rows of `batch`, deciding each job once its last row was
    /// taken.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when a history does not fit in memory, and
    /// [`StateError::Unavailable`] when a column is absent or not of its type.
    fn take(&mut self, batch: &RecordBatch) -> Result<(), StateError> {
        let versions = LifecycleRows::new(batch).map_err(|error| undecoded(&error))?;
        let frames = FrameRows::new(batch).map_err(|error| undecoded(&error))?;
        for row in 0..batch.num_rows() {
            let execution = versions.execution(row);
            if self.current.as_ref().map(|proof| proof.job.execution_id) != execution {
                self.decide()?;
                self.current = self
                    .jobs
                    .iter()
                    .find(|job| Some(job.execution_id) == execution)
                    .map(|job| Proof::new(self.tenant, job, self.ledger))
                    .transpose()?;
            }
            let Some(Proof {
                key, said, folding, ..
            }) = &mut self.current
            else {
                continue;
            };
            if !frames.present(row) {
                said.take(self.tenant, batch, &versions, row);
            } else if let Some(folding) = folding
                && let Some(frame) = frames.frame(*key, row)
            {
                folding.reader.take(held(frame, self.ledger)?);
            }
        }
        Ok(())
    }

    /// Decide the job whose rows ended, if one was arriving.
    ///
    /// # Errors
    /// As [`Proof::contradiction`].
    fn decide(&mut self) -> Result<(), StateError> {
        let Some(proof) = self.current.take() else {
            return Ok(());
        };
        let job = proof.job;
        match proof.contradiction()? {
            None => self.proven.push(PublishedLifecycle {
                execution_id: job.execution_id,
                version: job.version,
            }),
            Some(reason) => {
                tracing::warn!(tenant_id = %self.tenant, execution_id = %job.execution_id, version = job.version, reason, "a settled job is not proven published; it is kept");
            }
        }
        Ok(())
    }

    /// Those proven, once the read ended cleanly.
    ///
    /// # Errors
    /// As [`Self::decide`].
    fn finish(mut self) -> Result<Vec<PublishedLifecycle>, StateError> {
        self.decide()?;
        Ok(self.proven)
    }
}

/// What was read of one settled job.
struct Proof<'p> {
    /// The job, as its row holds it.
    job: &'p PendingLifecycle,
    /// Its identity in Bifrost.
    key: HistoryKey,
    /// What its published versions said.
    said: Said,
    /// The history its row selects; `None` when no input was activated.
    folding: Option<Folding>,
}

impl<'p> Proof<'p> {
    /// Nothing read yet of `job` of `tenant`.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when its history does not fit `ledger`.
    fn new(
        tenant: DataTenantId,
        job: &'p PendingLifecycle,
        ledger: &ByteLedger,
    ) -> Result<Self, StateError> {
        let key = HistoryKey {
            tenant,
            execution: job.execution_id,
            admission_at: job.admission_at,
        };
        let folding = job
            .selected
            .map(|selected| Folding::new(ledger, key, pointer(selected)))
            .transpose()?;
        Ok(Self {
            job,
            key,
            said: Said::default(),
            folding,
        })
    }

    /// Why the published records cannot answer for the job; `None` when they
    /// do.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when its history does not fit in memory.
    fn contradiction(mut self) -> Result<Option<String>, StateError> {
        let history = self.folding.take().map(Folding::finish).transpose();
        let end = match history.map_err(StateError::from) {
            Ok(history) => history.map(|history| {
                let mut end = history.end();
                if let Some(won) = &mut end.selected {
                    // A published instant holds microseconds.
                    won.started_at = won.started_at.trunc_subsecs(6);
                    won.ended_at = won.ended_at.trunc_subsecs(6);
                }
                end
            }),
            Err(StateError::Busy) => return Err(StateError::Busy),
            Err(error) => return Ok(Some(error.to_string())),
        };
        let expected = match Lifecycle::committed(committed(self.job), end.as_ref()) {
            Ok(expected) => expected,
            Err(error) => return Ok(Some(error.to_string())),
        };
        let Some((parent, key, published)) = self.said.end() else {
            return Ok(Some("no end is published under one parent".to_owned()));
        };
        let same_parent = matches!(
            parent,
            CardPermissionScope::Version { uid, .. } if *uid == self.job.card_uid
        );
        let reason = if key != self.key {
            "it is published under another admission"
        } else if !same_parent {
            "it is published under another parent"
        } else if published != expected {
            "another end is published"
        } else {
            return Ok(None);
        };
        Ok(Some(reason.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::DateTime;
    use serde_json::json;
    use uuid::Uuid;
    use vala_verify_history::{Admission, Candidate, Fact, Facts, Pointer};
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::ids::{CardUid, ExecutionId, VerificationResultId};
    use wyrd_spec::verification::state::{ExecutionIdentity, TerminalSelection};
    use wyrd_spec::verification::{VerificationError, VerificationExecutionStatus};
    use wyrd_sql::queries::verifier_executions::{ExecutionOrigin, ProgressPointer};

    use super::super::tests::{Row, batch, winner, with};
    use super::*;

    /// One stored row and its payload.
    type Stored = (Row, Option<Vec<u8>>);

    /// A fresh Card UID.
    ///
    /// # Panics
    /// Never: a new version 7 UUID is one.
    fn uid() -> CardUid {
        CardUid::from_uuid(Uuid::now_v7()).expect("a Card uid")
    }

    /// `pointer` as a queue row holds it.
    fn stored(pointer: Pointer) -> ProgressPointer {
        ProgressPointer {
            revision: pointer.revision,
            digest: *pointer.digest.as_bytes(),
        }
    }

    /// `row` with each of `changes` made.
    fn changed(row: Row, changes: &[(&str, Option<&str>)]) -> Row {
        changes
            .iter()
            .fold(row, |row, (column, value)| with(row, column, *value))
    }

    /// The rows of the frames of `revision`, as they are stored.
    fn frames(revision: &Candidate) -> Vec<Stored> {
        let empty: Row = winner(revision.chain().key().execution)
            .into_iter()
            .map(|(name, _)| (name, None))
            .collect();
        revision
            .frames()
            .map(|frame| {
                let header = &frame.header;
                let parent = header.parent;
                let row = [
                    ("execution_id", Some(header.key.execution.to_string())),
                    ("admission_at", Some(header.key.admission_at.to_rfc3339())),
                    (
                        "kind",
                        Some(parent.map_or("input", |_| "progress").to_owned()),
                    ),
                    ("format", Some(header.format.to_string())),
                    ("sequence", Some(header.pointer.revision.to_string())),
                    ("digest", Some(header.pointer.digest.to_string())),
                    (
                        "predecessor_digest",
                        parent.map(|parent| parent.predecessor.to_string()),
                    ),
                    (
                        "input_digest",
                        parent.map(|parent| parent.input.to_string()),
                    ),
                    ("facts", Some(header.facts.to_string())),
                    ("ordinal", Some(frame.ordinal.to_string())),
                    ("frames", Some(frame.frames.to_string())),
                ];
                let row = row.iter().fold(empty.clone(), |row, (column, value)| {
                    with(row, column, value.as_deref())
                });
                (row, Some(frame.bytes.to_vec()))
            })
            .collect()
    }

    /// A completed job of `tenant` with everything published of it: its end,
    /// its outcome, then its input.
    ///
    /// # Panics
    /// Panics when the history does not encode.
    fn completed(tenant: DataTenantId) -> (PendingLifecycle, Vec<Stored>) {
        let ledger = ByteLedger::new(u64::MAX);
        let key = HistoryKey {
            tenant,
            execution: ExecutionId::new_v7(),
            admission_at: DateTime::UNIX_EPOCH,
        };
        let card = |kind: &str| {
            let card = json!({"kind": kind, "name": "proven", "version": "1.0.0", "uid": uid()});
            serde_json::from_value(card).expect("a Card reference")
        };
        let admission = Admission {
            identity: ExecutionIdentity {
                verifier: card("Verifier"),
                subject: card("Service"),
                deployment_environment: None,
                group_id: None,
                owner_card_uid: None,
            },
            inputs: BTreeMap::new(),
            routes: BTreeMap::new(),
            source: None,
        };
        let input = Candidate::input(key, &admission, &ledger).expect("an input");
        let selection = TerminalSelection {
            result_id: VerificationResultId::new_v7(),
            // The history keeps what a published instant cannot.
            started_at: DateTime::from_timestamp_nanos(1_999),
            ended_at: DateTime::from_timestamp_nanos(2_999),
            outcome: serde_json::from_value(json!({
                "verdict": "passed", "requirements": [], "steps": [], "evidence": {},
            }))
            .expect("an outcome"),
        };
        let mut facts = Facts::new(&ledger);
        facts.capture_if(
            &Fact::Selected(std::borrow::Cow::Borrowed(&selection)),
            |_, _| true,
        );
        let outcome = input.chain().next(facts).expect("an outcome");
        let parent = uid();
        let job = PendingLifecycle {
            execution_id: key.execution,
            admission_at: key.admission_at,
            version: 3,
            origin: ExecutionOrigin::MANUAL,
            status: VerificationExecutionStatus::Completed,
            effective_at: key.admission_at,
            verifier_card_uid: uid(),
            verifier_version: "1.0.0".to_owned(),
            card_uid: parent.clone(),
            owner_card_uid: None,
            binding_id: None,
            group_id: None,
            trigger: None,
            window: None,
            run_id: None,
            attribution: Attribution::new(
                PrincipalId::new(Uuid::now_v7()),
                PrincipalId::new(Uuid::now_v7()),
            ),
            deployment_environment: None,
            selected: Some(stored(outcome.pointer())),
            error: None,
            result_id: Some(selection.result_id),
        };
        let end = changed(
            winner(key.execution),
            &[
                ("input_digest", Some(&input.pointer().digest.to_string())),
                ("lifecycle_version", Some("3")),
                ("origin", Some("submitted")),
                (
                    "accepted_digest",
                    Some(&outcome.pointer().digest.to_string()),
                ),
                ("result_id", Some(&selection.result_id.to_string())),
                ("started_at", Some("1970-01-01T00:00:00.000001Z")),
                ("ended_at", Some("1970-01-01T00:00:00.000002Z")),
                ("subject_card_uid", Some(parent.as_str())),
            ],
        );
        let mut rows = vec![(end, None)];
        rows.extend(frames(&outcome));
        rows.extend(frames(&input));
        (job, rows)
    }

    /// Which of `jobs` of `tenant` the published `rows` prove.
    ///
    /// # Panics
    /// Panics when the rows are not read.
    fn proven(
        tenant: DataTenantId,
        jobs: &[&PendingLifecycle],
        rows: &[Stored],
    ) -> Vec<ExecutionId> {
        let ledger = ByteLedger::new(u64::MAX);
        let mut proofs = Proofs::new(tenant, jobs, &ledger);
        proofs.take(&batch(rows)).expect("the rows are read");
        let proven = proofs.finish().expect("nothing is refused");
        proven.iter().map(|job| job.execution_id).collect()
    }

    /// A completed job is proven by the end its row holds and the whole
    /// history that end selects. A job whose admission, parent, version,
    /// status, selected pair or result is not what was published, an end
    /// whose verdict or input is not its history's, and a history missing any
    /// revision keep the job.
    ///
    /// # Panics
    /// Panics when the job is not proven, or is by records that differ.
    #[test]
    fn a_completed_job_is_proven_by_its_end_and_whole_history() {
        let tenant = DataTenantId::new_v7();
        let (job, rows) = completed(tenant);
        assert_eq!(proven(tenant, &[&job], &rows), [job.execution_id]);

        let cancelled = VerificationError {
            code: "cancelled".to_owned(),
            message: "the execution was cancelled".to_owned(),
        };
        let selected = job.selected.expect("a selection");
        for changed in [
            PendingLifecycle {
                admission_at: DateTime::from_timestamp_nanos(1_000),
                ..job.clone()
            },
            PendingLifecycle {
                card_uid: uid(),
                ..job.clone()
            },
            PendingLifecycle {
                version: 4,
                ..job.clone()
            },
            PendingLifecycle {
                status: VerificationExecutionStatus::Cancelled,
                error: Some(cancelled),
                result_id: None,
                ..job.clone()
            },
            PendingLifecycle {
                selected: Some(ProgressPointer {
                    digest: [9; 32],
                    ..selected
                }),
                ..job.clone()
            },
            PendingLifecycle {
                result_id: Some(VerificationResultId::new_v7()),
                ..job.clone()
            },
        ] {
            assert_eq!(proven(tenant, &[&changed], &rows), [], "{changed:?}");
        }
        for (column, value) in [
            ("verdict", "failed"),
            ("input_digest", &*"03".repeat(32)),
            ("accepted_digest", &*"03".repeat(32)),
            ("admission_at", "1970-01-02T00:00:00Z"),
        ] {
            let mut other = rows.clone();
            other[0].0 = with(other[0].0.clone(), column, Some(value));
            assert_eq!(proven(tenant, &[&job], &other), [], "{column}");
        }
        for missing in 0..rows.len() {
            let mut fewer = rows.clone();
            fewer.remove(missing);
            assert_eq!(proven(tenant, &[&job], &fewer), [], "without row {missing}");
        }
    }

    /// Jobs of one page are decided apart: one whose history is corrupt and
    /// one never published are kept, and those around them are proven.
    ///
    /// # Panics
    /// Panics when a job's records decide another's.
    #[test]
    fn one_unprovable_job_leaves_the_rest_of_its_page() {
        let tenant = DataTenantId::new_v7();
        let [
            (first, mut rows),
            (corrupt, mut bad),
            (unpublished, _),
            (last, more),
        ] = std::array::from_fn(|_| completed(tenant));
        bad[2].1 = Some(b"not what was selected".to_vec());
        rows.extend(bad);
        rows.extend(more);
        assert_eq!(
            proven(tenant, &[&first, &corrupt, &unpublished, &last], &rows),
            [first.execution_id, last.execution_id]
        );
    }

    /// A job that ended before its input was activated selects no history and
    /// is proven by its published end alone, which must still name the job's
    /// parent and the error it ended with.
    ///
    /// # Panics
    /// Panics when it is not proven, or is without either.
    #[test]
    fn a_job_without_an_input_still_needs_its_parent_and_error() {
        let tenant = DataTenantId::new_v7();
        let (mut job, mut rows) = completed(tenant);
        job.status = VerificationExecutionStatus::Errored;
        job.selected = None;
        job.result_id = None;
        job.error = Some(VerificationError {
            code: "refused".to_owned(),
            message: "it was refused".to_owned(),
        });
        rows.truncate(1);
        let mut end = changed(
            rows[0].0.clone(),
            &[
                ("status", Some("errored")),
                ("disposition", Some("error")),
                ("error_code", Some("refused")),
                ("error_message", Some("it was refused")),
            ],
        );
        for column in [
            "input_digest",
            "accepted_revision",
            "accepted_digest",
            "result_id",
            "verdict",
            "started_at",
        ] {
            end = with(end, column, None);
        }
        let read = |end: Row| proven(tenant, &[&job], &[(end, None)]);
        assert_eq!(read(end.clone()), [job.execution_id]);
        for (column, value) in [
            ("subject_card_uid", None),
            ("subject_card_uid", Some(uid().as_str())),
            ("error_code", Some("cancelled")),
        ] {
            assert_eq!(read(with(end.clone(), column, value)), [], "{column}");
        }
    }
}
