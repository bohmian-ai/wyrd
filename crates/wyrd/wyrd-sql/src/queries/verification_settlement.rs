//! Settlement of completed executions: the queue's fence, then what each win
//! causes.
//!
//! [`Completion::settle_many`] is where the server wires producers to
//! completion. The queue decides which completions won; the group and pull
//! request owners then record what they keep, and the Operator owner creates
//! the due deliveries, all in the caller's transaction. Each owner finds its
//! executions by its own rows, so an execution of any producer that keeps
//! nothing settles here unchanged.

use sqlx::Error as SqlxError;
use sqlx::types::Uuid;
use wyrd_spec::card::operator::DriftCounts;
use wyrd_spec::ids::VerificationResultId;
use wyrd_spec::verification::VerificationVerdict;

use super::operator_dispatches::{DueReaction, OperatorDispatchQueue};
use super::verifier_executions::{
    ExecutionLease, Settlement, VerifierExecutionQueue, lock_judged_groups,
    record_source_extracted, settle_group_verdict, timed,
};
use crate::TenantConn;

/// One claimed execution's completion.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    /// Settlement identity.
    pub lease: ExecutionLease,
    /// The staged result the execution points at.
    pub result_id: VerificationResultId,
    /// The settled verdict, which decides whether Operators are dispatched.
    pub verdict: VerificationVerdict,
    /// The runner's failure summary, frozen into each dispatch.
    pub summary: String,
    /// The counts of the Verifier's one drift check, when it has exactly one.
    pub drift: Option<DriftCounts>,
    /// Whether the execution extracted an admitted pull request source, which
    /// makes a review eligible as a later one's baseline.
    pub pr_source_extracted: bool,
}

impl Completion {
    /// Settle this completion alone: [`Self::settle_many`] of one.
    ///
    /// # Errors
    /// As [`Self::settle_many`].
    pub async fn settle(&self, conn: &mut TenantConn<'_>) -> Result<Settlement, SqlxError> {
        let settled = Self::settle_many(conn, std::slice::from_ref(self)).await?;
        Ok(settled.first().copied().unwrap_or(Settlement::StaleLease))
    }

    /// Settle claimed executions of the caller's tenant `completed`, each
    /// pointing at its staged result, with what each win causes.
    ///
    /// The queue decides each completion on its own: [`Settlement::Applied`]
    /// when this call won, [`Settlement::Replayed`] when the same token and
    /// result had already completed it, and [`Settlement::StaleLease`]
    /// otherwise. Only a win has effects, all in the caller's transaction, so
    /// a replay or a stale lease adds nothing and holds back none of the
    /// others. The returned settlements align with `completions`.
    ///
    /// A `failed` execution dispatches each Operator its binding froze;
    /// passed and inconclusive ones and submissions dispatch nothing. An
    /// execution judging a group dispatches when its verdict changes the
    /// group's preceding one instead, compared in the order given. Its
    /// binding is locked first, for the rest of the transaction, and queue
    /// rows after it. The verdict itself is not stored on the execution:
    /// Bifrost owns it.
    ///
    /// # Errors
    /// Returns the database error when a statement fails, or a decode error
    /// when the frozen Operators are malformed; the caller's transaction is
    /// then unusable and nothing in it should commit.
    #[tracing::instrument(skip_all, fields(operation = "verification.executions.complete_many", completions = completions.len()))]
    pub async fn settle_many(
        conn: &mut TenantConn<'_>,
        completions: &[Self],
    ) -> Result<Vec<Settlement>, SqlxError> {
        timed("complete_many", async {
            let executions: Vec<Uuid> = completions.iter().map(Self::execution).collect();
            let judged = lock_judged_groups(conn, &executions).await?;
            let leased: Vec<_> = completions.iter().map(|c| (c.lease, c.result_id)).collect();
            let settlements = VerifierExecutionQueue::complete_leased(conn, &leased).await?;
            let won: Vec<&Self> = completions
                .iter()
                .zip(&settlements)
                .filter(|(_, settled)| **settled == Settlement::Applied)
                .map(|(completion, _)| completion)
                .collect();

            let mut reactions = Vec::new();
            for completion in &won {
                let execution = completion.execution();
                let (reacts, preceding) = if judged.contains(&execution) {
                    let changed = settle_group_verdict(conn, execution, completion.verdict).await?;
                    (changed.is_some(), changed)
                } else {
                    (completion.verdict == VerificationVerdict::Failed, None)
                };
                if reacts {
                    reactions.push(DueReaction {
                        execution_id: execution,
                        verdict: completion.verdict,
                        summary: &completion.summary,
                        drift: completion.drift,
                        preceding,
                    });
                }
            }
            OperatorDispatchQueue::create(conn, &reactions).await?;

            let extracted: Vec<Uuid> = won
                .iter()
                .filter(|completion| completion.pr_source_extracted)
                .map(|completion| completion.execution())
                .collect();
            if !extracted.is_empty() {
                record_source_extracted(conn, &extracted).await?;
            }
            Ok(settlements)
        })
        .await
    }

    /// The completed execution's stored identity.
    fn execution(&self) -> Uuid {
        self.lease.execution_id.as_uuid()
    }
}
