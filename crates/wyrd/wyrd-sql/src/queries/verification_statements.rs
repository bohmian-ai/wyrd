//! The verification statements whose text depends on the database schema.
//!
//! The prospective `verification_retirement` migration changes what these
//! statements read, write and call, and is applied only to isolated fixture
//! stores until it is registered. Each owner runs one implementation over
//! whichever statements its connection carries.

use crate::queries::operator_dispatches;
use crate::queries::verifier_executions::{self, completion, grouped, jobs, pull_requests};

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
    /// Insert of a batch of bindings' work refused before admission.
    pub(crate) refuse_jobs: &'static str,
    /// Read of one execution's status.
    pub(crate) execution_status: &'static str,
    /// Read of a pull request's newest review generation.
    pub(crate) current_review: &'static str,
    /// Read of the review generation an explicit request's key admitted.
    pub(crate) requested_review: &'static str,
    /// Read of one review member by its execution; `None` where only the
    /// execution's own row keeps its review.
    pub(crate) review_member: Option<&'static str>,
    /// Record of queued executions as their review's members; `None` where
    /// a job's own row keeps its review.
    pub(crate) hold_members: Option<&'static str>,
    /// Whether [`Self::review_tenants`] and [`Self::current_reviews`] each read
    /// one page after a cursor; otherwise each takes no argument and reads all.
    pub(crate) reviews_paged: bool,
    /// Read of the tenants holding an active review generation.
    pub(crate) review_tenants: &'static str,
    /// Read of the executions of every active review generation.
    pub(crate) current_reviews: &'static str,
    /// End of one pull request's reviews.
    pub(crate) deactivate_review: &'static str,
    /// End of every review of repositories a tenant can no longer reach.
    pub(crate) cancel_repositories: &'static str,
    /// Read of the subscribers of one commit's deferred evidence.
    pub(crate) evidence_subscribers: &'static str,
    /// Wake of the reviews parked on one commit's deferred evidence.
    pub(crate) wake_evidence: &'static str,
    /// Read of the earlier review an execution is compared with.
    pub(crate) review_baseline: &'static str,
    /// Record that completed reviews extracted their source.
    pub(crate) record_source_extracted: &'static str,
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
        refuse_jobs: jobs::REFUSE_JOBS_INSTALLED_SQL,
        execution_status: verifier_executions::STATUS_INSTALLED_SQL,
        current_review: pull_requests::CURRENT_INSTALLED_SQL,
        requested_review: pull_requests::REQUESTED_INSTALLED_SQL,
        review_member: None,
        hold_members: None,
        reviews_paged: false,
        review_tenants: pull_requests::PULL_REQUEST_TENANTS_INSTALLED_SQL,
        current_reviews: pull_requests::CURRENT_EXECUTIONS_INSTALLED_SQL,
        deactivate_review: pull_requests::DEACTIVATE_INSTALLED_SQL,
        cancel_repositories: pull_requests::CANCEL_REPOSITORIES_INSTALLED_SQL,
        evidence_subscribers: pull_requests::SUBSCRIBERS_INSTALLED_SQL,
        wake_evidence: pull_requests::WAKE_INSTALLED_SQL,
        review_baseline: pull_requests::BASELINE_INSTALLED_SQL,
        record_source_extracted: completion::RECORD_SOURCE_EXTRACTED_INSTALLED_SQL,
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
        refuse_jobs: jobs::REFUSE_JOBS_SQL,
        execution_status: verifier_executions::STATUS_SQL,
        current_review: pull_requests::CURRENT_SQL,
        requested_review: pull_requests::REQUESTED_SQL,
        review_member: Some(pull_requests::MEMBER_SQL),
        hold_members: Some(pull_requests::HOLD_MEMBERS_SQL),
        reviews_paged: true,
        review_tenants: pull_requests::PULL_REQUEST_TENANTS_SQL,
        current_reviews: pull_requests::CURRENT_EXECUTIONS_SQL,
        deactivate_review: pull_requests::DEACTIVATE_SQL,
        cancel_repositories: pull_requests::CANCEL_REPOSITORIES_SQL,
        evidence_subscribers: pull_requests::SUBSCRIBERS_SQL,
        wake_evidence: pull_requests::WAKE_SQL,
        review_baseline: pull_requests::BASELINE_SQL,
        record_source_extracted: completion::RECORD_SOURCE_EXTRACTED_SQL,
        previous_group: completion::PREVIOUS_GROUP_SQL,
        record_group_verdict: completion::RECORD_GROUP_VERDICT_SQL,
        complete: completion::COMPLETE_SQL,
        insert_dispatch: completion::INSERT_DISPATCH_SQL,
        exhaust_dispatches: operator_dispatches::EXHAUST_SQL,
        claim_dispatch: operator_dispatches::CLAIM_SQL,
    };
}
