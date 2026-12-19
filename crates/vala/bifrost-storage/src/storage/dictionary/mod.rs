//! Immutable prepared-dictionary backing: fingerprint identity, cached
//! fingerprint tables, byte lengths, validity, and the retained cache
//! ownership that execution borrows.
//!
//! Storage owns what a dictionary *is* and who retains it; execution owns
//! preparation, session lookup, physical slicing, and binding over it.

pub mod cache;
pub mod derive;
#[cfg(any(test, feature = "test-support"))]
pub mod diagnostics;
pub mod hash;
pub mod key;
pub mod onpair;
