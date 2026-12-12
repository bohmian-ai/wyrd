//! Server-owned document extraction and bounded inspection.
//!
//! Hosted verification is the only consumer: `extract` actions, `fs.extract`,
//! workspace evidence views, citation validation, and `artifacts.open` all
//! read original bytes through this one implementation, which produces the
//! IO-free [`ExtractOutput`](wyrd_spec::card::verifier::extract::ExtractOutput)
//! contract `wyrd-spec` owns. Clients never parse documents.

mod extract;
mod inspect;

pub use extract::{
    EXTRACT_VERSION, ExtractError, ExtractLimits, Extraction, lines, locates, quoted, units,
    zip_guard,
};
pub use inspect::{Image, TableSlice};
