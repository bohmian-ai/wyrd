//! The verification statements whose text depends on the database schema.
//!
//! The prospective `verification_retirement` migration changes what these
//! statements read, write and call, and is applied only to isolated fixture
//! stores until it is registered. Each owner runs one implementation over
//! whichever statements its connection carries.

use crate::queries::operator_dispatches;
use crate::queries::verifier_executions::{self, completion, grouped, jobs};

/// One schema's statements.
///
/// The two instances of a statement take the same parameters and return the
/// same columns.
pub(crate) struct VerificationStatements {
    /// Insert of one admitted job.
    pub(crate) insert_job: &'static str,
    /// Read of the executions a batch of request keys hold.
    pub(crate) key_holders: &'static str,
    /// Assignment of request keys to the executions just queued under them.
    pub(crate) hold_keys: &'static str,
    /// Read of one binding with the latest execution it admitted.
    pub(crate) binding_targets: &'static str,
    /// Read of the executions a batch of group selections were admitted as.
    pub(crate) group_holders: &'static str,
    /// Assignment of group selections to the executions admitted for them;
    /// `None` where a job's own row keeps its selection.
    pub(crate) hold_selections: Option<&'static str>,
    /// Insert of one group refused before admission.
    pub(crate) refuse_group: &'static str,
    /// The verdict a group execution's own is compared with.
    pub(crate) previous_group: &'static str,
    /// Record of a group execution's verdict as its group's latest.
    pub(crate) record_group_verdict: &'static str,
    /// Fenced completion of a batch of leased executions.
    pub(crate) complete: &'static str,
    /// Insert of one reaction dispatch of a settled execution.
    pub(crate) insert_dispatch: &'static str,
    /// Failure of every dispatch that can no longer be attempted.
    pub(crate) exhaust_dispatches: &'static str,
    /// Leased claim of the next due dispatch.
    pub(crate) claim_dispatch: &'static str,
}

impl VerificationStatements {
    /// Statements of the registered migrations.
    pub(crate) const INSTALLED: Self = Self {
        insert_job: jobs::INSERT_JOB_INSTALLED_SQL,
        key_holders: verifier_executions::KEY_HOLDERS_INSTALLED_SQL,
        hold_keys: verifier_executions::HOLD_KEYS_INSTALLED_SQL,
        binding_targets: verifier_executions::BINDING_TARGETS_INSTALLED_SQL,
        group_holders: grouped::HOLDERS_INSTALLED_SQL,
        hold_selections: None,
        refuse_group: grouped::REFUSE_INSTALLED_SQL,
        previous_group: completion::PREVIOUS_GROUP_INSTALLED_SQL,
        record_group_verdict: completion::RECORD_GROUP_VERDICT_INSTALLED_SQL,
        complete: completion::COMPLETE_INSTALLED_SQL,
        insert_dispatch: completion::INSERT_DISPATCH_INSTALLED_SQL,
        exhaust_dispatches: operator_dispatches::EXHAUST_INSTALLED_SQL,
        claim_dispatch: operator_dispatches::CLAIM_INSTALLED_SQL,
    };

    /// Statements of the prospective `verification_retirement` migration.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) const RETIREMENT: Self = Self {
        insert_job: jobs::INSERT_JOB_SQL,
        key_holders: verifier_executions::KEY_HOLDERS_SQL,
        hold_keys: verifier_executions::HOLD_KEYS_SQL,
        binding_targets: verifier_executions::BINDING_TARGETS_SQL,
        group_holders: grouped::HOLDERS_SQL,
        hold_selections: Some(grouped::HOLD_SELECTIONS_SQL),
        refuse_group: grouped::REFUSE_SQL,
        previous_group: completion::PREVIOUS_GROUP_SQL,
        record_group_verdict: completion::RECORD_GROUP_VERDICT_SQL,
        complete: completion::COMPLETE_SQL,
        insert_dispatch: completion::INSERT_DISPATCH_SQL,
        exhaust_dispatches: operator_dispatches::EXHAUST_SQL,
        claim_dispatch: operator_dispatches::CLAIM_SQL,
    };
}
