//! Server-owned document extraction and bounded inspection.
//!
//! Hosted verification is the only consumer: `extract` actions, `fs.extract`,
//! workspace evidence views, citation validation, and `artifacts.open` all
//! read original bytes through this one implementation, which produces the
//! IO-free [`ExtractOutput`](wyrd_spec::card::verifier::extract::ExtractOutput)
//! contract `wyrd-spec` owns. Clients never parse documents.

mod extract;
mod inspect;
mod json;
mod units;
pub use json::{action_value, decode, reload};
pub use units::{Units, lines};

pub use extract::{
    EXTRACT_VERSION, ExtractError, ExtractLimits, Extraction, locates, quoted, zip_guard,
};
pub use inspect::{Image, TableSlice};
