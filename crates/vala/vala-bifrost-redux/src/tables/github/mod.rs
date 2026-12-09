//! GitHub-owned Bifrost tables.
//!
//! `bifrost.github.pull_request_reviews` records one row per Verifier
//! execution admitted for a pull request review generation; verification
//! keeps every execution's own state, results and output.

mod pull_request_reviews;

pub use pull_request_reviews::{
    AdmissionDisposition, FrozenMember, PullRequestReview, PullRequestReviewsTable,
};
