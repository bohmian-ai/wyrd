//! Fenced completion of leased executions.
//!
//! The queue decides which completions won and nothing else. What a win causes
//! belongs to the producers, which
//! [`Completion`](crate::queries::verification_settlement::Completion) settles
//! in the same transaction.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use sqlx::Error as SqlxError;
use sqlx::types::Uuid;
use wyrd_spec::ids::VerificationResultId;

use super::{ExecutionLease, Settlement, VerifierExecutionQueue};
use crate::TenantConn;

/// Complete the leased executions `$1` holding tokens `$2` with results `$3`,
/// aligned by position, through `wyrd.complete_verifier_executions`.
///
/// Returns the 1-based position of each completion that holds, `replayed`
/// when the same completion had already been applied; a lost lease or another
/// result returns nothing. The function locks one row at a time by primary key
/// in `execution_id` order, the order `wyrd.renew_verifier_leases` also locks in, so
/// its plan never depends on row estimates and concurrent batches and
/// renewals sharing executions never deadlock.
const COMPLETE_SQL: &str = r"
    SELECT ordinal, replayed FROM wyrd.complete_verifier_executions($1, $2, $3)
";

impl VerifierExecutionQueue {
    /// Mark leased executions of the caller's tenant `completed`, each
    /// pointing at its staged result, in one statement.
    ///
    /// Only the current lease holder can complete. Each completion is decided
    /// on its own: [`Settlement::Applied`] when this call won,
    /// [`Settlement::Replayed`] when the same token and result had already
    /// completed it, and [`Settlement::StaleLease`] otherwise. Of several
    /// results for one lease the first given wins. The returned settlements
    /// align with `completions`.
    ///
    /// # Errors
    /// Returns the database error when the statement fails, or a decode error
    /// when it answers a position it was not given.
    pub(crate) async fn complete_leased(
        conn: &mut TenantConn<'_>,
        completions: &[(ExecutionLease, VerificationResultId)],
    ) -> Result<Vec<Settlement>, SqlxError> {
        let executions: Vec<Uuid> = completions
            .iter()
            .map(|(lease, _)| lease.execution_id.as_uuid())
            .collect();
        let tokens: Vec<Uuid> = completions.iter().map(|(lease, _)| lease.token.0).collect();
        let results: Vec<Uuid> = completions.iter().map(|(_, id)| id.as_uuid()).collect();
        let settled: Vec<(i64, bool)> = sqlx::query_as(COMPLETE_SQL)
            .bind(executions)
            .bind(tokens)
            .bind(results)
            .fetch_all(&mut **conn.transaction())
            .await?;
        let mut settlements = vec![Settlement::StaleLease; completions.len()];
        for (ordinal, replayed) in settled {
            let settlement = usize::try_from(ordinal - 1)
                .ok()
                .and_then(|position| settlements.get_mut(position))
                .ok_or_else(|| SqlxError::Decode("a completion answered no position".into()))?;
            *settlement = if replayed {
                Settlement::Replayed
            } else {
                Settlement::Applied
            };
        }
        Ok(settlements)
    }
}
