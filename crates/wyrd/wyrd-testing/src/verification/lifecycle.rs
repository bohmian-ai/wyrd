//! Published lifecycles of a store that selects progress, at times and in an
//! order a test chooses.
//!
//! A runtime publishes an execution as it happens, so it can neither place one
//! across a past midnight nor deliver its versions out of order.
//! [`PublishedLifecycle`] stages the rows production stages, through the same
//! builder and outbox, without running anything.

use std::borrow::Cow;

use chrono::{DateTime, Utc};
use uuid::{NoContext, Timestamp, Uuid};
use vala_verify_history::{
    Admission, Candidate, Disposition, Fact, Facts, HistoryKey, Lifecycle, Terminal, Won,
};
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_outbox::scribe_outbox::{ScribeTable, ScribeWrite};
use wyrd_server_verification::inputs::InputOrigin;
use wyrd_server_verification::results::{ResultPayloadBuilder, ResultRun};
use wyrd_server_verification::{FrameOwner, StoredHistory};
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, VerificationResultId};
use wyrd_spec::verification::state::TerminalSelection;
use wyrd_spec::verification::{
    VerificationError, VerificationExecutionStatus, VerificationVerdict,
};

use super::{VerificationFixture, drift_outcome};

/// The score a losing outcome records, which no winner does.
pub const LOSING_SCORE: f64 = 99.0;

/// One execution a test publishes: its history when it wants the detail, and
/// each version of its lifecycle whenever it wants that to arrive.
pub struct PublishedLifecycle<'a> {
    /// The tenant's seeded state and outbox.
    fixture: &'a VerificationFixture,
    /// The Card verified, whose readers may see the execution.
    card: &'a CardUid,
    /// The Verifier judging it.
    verifier: &'a CardUid,
    /// The binding that activated it, if any.
    pub binding: Option<BindingId>,
    /// How its [running](Self::RUNNING) version stands.
    pub unended: VerificationExecutionStatus,
    /// Whether its input was activated; one refused first never is.
    pub activated: bool,
    /// Its identity and admission.
    key: HistoryKey,
    /// Its admitted input.
    input: Candidate,
    /// The outcome it settles on and the score that outcome records; one
    /// without is cancelled if it ends.
    won: Option<(Won, f64)>,
}

impl<'a> PublishedLifecycle<'a> {
    /// The highest version of an execution that has not ended.
    pub const RUNNING: i64 = 2;
    /// The one version that ends an execution.
    pub const ENDED: i64 = 3;

    /// One execution of `verifier` about `card`, admitted at `admission_at`
    /// and identified then, which `won` its `(ended_at, verdict, score)` or
    /// has none to win. Nothing is stored yet.
    ///
    /// # Panics
    /// Panics when the admission precedes the Unix epoch or does not encode.
    #[must_use]
    pub fn new(
        fixture: &'a VerificationFixture,
        (card, verifier): (&'a CardUid, &'a CardUid),
        binding: Option<BindingId>,
        admission_at: DateTime<Utc>,
        won: Option<(DateTime<Utc>, VerificationVerdict, f64)>,
    ) -> Self {
        let seconds = u64::try_from(admission_at.timestamp()).expect("after the epoch");
        let instant =
            Timestamp::from_unix(NoContext, seconds, admission_at.timestamp_subsec_nanos());
        let execution = ExecutionId::new(Uuid::new_v7(instant)).expect("a version 7 UUID");
        let key = HistoryKey {
            tenant: fixture.tenant,
            execution,
            admission_at,
        };
        let named = |kind: &str, uid: &CardUid| serde_json::json!({"kind": kind, "name": "published", "version": "1.0.0", "uid": uid});
        let admission: Admission = serde_json::from_value(serde_json::json!({
            "identity": {
                "verifier": named("Verifier", verifier),
                "subject": named("Service", card),
            },
            "inputs": {},
        }))
        .expect("the admission decodes");
        let input = Candidate::input(key, &admission, &ByteLedger::new(u64::MAX))
            .expect("the input is a revision");
        Self {
            fixture,
            card,
            verifier,
            binding,
            unended: VerificationExecutionStatus::Running,
            activated: true,
            key,
            input,
            won: won.map(|(ended_at, verdict, score)| {
                let won = Won {
                    result_id: VerificationResultId::new_v7(),
                    verdict,
                    started_at: admission_at,
                    ended_at,
                };
                (won, score)
            }),
        }
    }

    /// The execution's identity.
    #[must_use]
    pub const fn execution(&self) -> ExecutionId {
        self.key.execution
    }

    /// The result it settles on, if any.
    #[must_use]
    pub fn result(&self) -> Option<VerificationResultId> {
        self.won.map(|(won, _)| won.result_id)
    }

    /// The revision selecting an outcome of `won`, whose one drift requirement
    /// scored `score`.
    ///
    /// # Panics
    /// Panics when the revision does not encode.
    fn outcome(&self, won: Won, score: f64) -> Candidate {
        let mut facts = Facts::new(&ByteLedger::new(u64::MAX));
        let selection = TerminalSelection {
            result_id: won.result_id,
            started_at: won.started_at,
            ended_at: won.ended_at,
            outcome: drift_outcome(won.verdict, score),
        };
        assert!(facts.capture_if(&Fact::Selected(Cow::Owned(selection)), |_, _| true));
        let next = self.input.chain().next(facts);
        next.expect("an outcome is a revision")
    }

    /// Store the input and, once the execution ends, the outcome it won behind
    /// a sibling that lost and scored [`LOSING_SCORE`]. Returns once Scribe
    /// acknowledges each.
    ///
    /// # Panics
    /// Panics when a frame does not encode or is lost.
    pub async fn store_history(&self) {
        let mut frames: Vec<_> = self.input.frames().collect();
        let decided = self.won.map(|(won, score)| {
            let lost = Won {
                result_id: VerificationResultId::new_v7(),
                ..won
            };
            [self.outcome(lost, LOSING_SCORE), self.outcome(won, score)]
        });
        frames.extend(decided.iter().flatten().flat_map(Candidate::frames));
        let owner = FrameOwner {
            parent: self.card.clone(),
            attribution: Attribution::unresolved(),
            activity: None,
        };
        StoredHistory::store(&self.fixture.outbox, &owner, &frames).await;
    }

    /// Stage `version` of the lifecycle: queued, [running](Self::RUNNING), or
    /// [ended](Self::ENDED). Staging one again repeats it, and versions may be
    /// staged in any order.
    ///
    /// # Panics
    /// Panics when the row does not build or the outbox refuses it.
    pub fn publish(&self, version: i64) {
        let terminal = (version == Self::ENDED).then(|| match self.won {
            Some((won, score)) => Terminal {
                selected: Some(self.outcome(won, score).pointer()),
                disposition: Disposition::Won(won),
            },
            None => Terminal {
                selected: self.activated.then(|| self.input.pointer()),
                disposition: Disposition::Stopped(VerificationError {
                    code: "cancelled".to_owned(),
                    message: "cancelled before a result".to_owned(),
                }),
            },
        });
        let lifecycle = Lifecycle {
            execution: self.key.execution,
            version,
            status: match version {
                Self::ENDED if self.won.is_some() => VerificationExecutionStatus::Completed,
                Self::ENDED => VerificationExecutionStatus::Cancelled,
                Self::RUNNING => self.unended,
                _ => VerificationExecutionStatus::Pending,
            },
            input: self.activated.then(|| self.input.pointer().digest),
            terminal,
        };
        let at = self.key.admission_at;
        let origin = self
            .binding
            .map_or(InputOrigin::Submitted, |_| InputOrigin::Schedule);
        let row = ResultPayloadBuilder::new(
            ResultRun {
                execution_id: self.key.execution,
                run_id: None,
                verifier_version: "1.0.0",
                card_uid: self.card,
                subject: None,
                owner_card_uid: Some(self.card),
                group_id: None,
                deployment_environment: None,
                binding_id: self.binding,
                trigger: None,
                window: None,
            },
            self.verifier,
            at,
            at,
        )
        .lifecycle(&lifecycle, origin, at)
        .expect("the lifecycle row builds")
        .row;
        let staged = self.fixture.outbox.stage(
            self.key.tenant,
            ScribeWrite::Direct {
                rows: vec![(ScribeTable::Executions, row)],
                attribution: Attribution::unresolved(),
            },
        );
        assert!(staged, "the outbox accepts the lifecycle");
    }
}
