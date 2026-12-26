//! Verification execution, approvals, citation index, claim delivery, deferred evidence,
//! direct execution, durable verifier work, hosted artifacts/compaction/files, and operator
//! delivery server journeys.

mod pg_approvals;
mod pg_citation_index;
mod pg_claim_delivery;
mod pg_deferred_evidence;
mod pg_direct_execution;
mod pg_durable_verifier_work;
mod pg_hosted_artifacts;
mod pg_hosted_compaction;
mod pg_hosted_files;
mod pg_operator_delivery;
mod pg_queued_admission;
mod pg_verification_groups;
mod pg_verification_routes;
mod pg_verification_runtime;
mod pg_verify_search;

/// Local newtype over [`wyrd_testing::server_journeys::github_pr::Deployment`]
/// so `pg_approvals` and `pg_deferred_evidence` keep their focused inherent
/// helpers without duplicating the shared GitHub PR deployment owner.
pub(crate) struct VerifDeployment(pub(crate) wyrd_testing::server_journeys::github_pr::Deployment);

impl std::ops::Deref for VerifDeployment {
    type Target = wyrd_testing::server_journeys::github_pr::Deployment;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl VerifDeployment {
    pub(crate) async fn start_with(runtime: bool) -> Self {
        Self(wyrd_testing::server_journeys::github_pr::Deployment::start_with(runtime).await)
    }

    pub(crate) async fn start_limited(limits: wyrd_server_verification::RuntimeLimits) -> Self {
        Self(wyrd_testing::server_journeys::github_pr::Deployment::start_limited(limits).await)
    }

    pub(crate) async fn launch(
        configure: impl FnOnce(
            wyrd_testing::WyrdTestServerBuilder,
        ) -> wyrd_testing::WyrdTestServerBuilder,
    ) -> Self {
        Self(wyrd_testing::server_journeys::github_pr::Deployment::launch(configure).await)
    }
}
