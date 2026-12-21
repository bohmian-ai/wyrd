//! Development fixture crate.
//!
//! SQL fixtures are feature-gated so non-Postgres fixture users do not pull in
//! embedded database dependencies.

pub mod google;
pub mod metrics;

#[cfg(feature = "gateway-upstream")]
pub mod gateway_upstream;

#[cfg(feature = "pg")]
pub mod pg;

#[cfg(feature = "pg")]
pub mod cards;

/// Asserts that no `.rs` source file under `path` imports or references `sqlx`.
///
/// Walks `path` recursively and fails when any Rust source file contains
/// `sqlx::` or `use sqlx`.
///
/// # Panics
/// Panics when a directory or source file cannot be read, or when any `.rs`
/// file under `path` references `sqlx`.
pub fn assert_no_sqlx_in_dir(path: impl AsRef<std::path::Path>) {
    for entry in std::fs::read_dir(path).expect("source directory is readable") {
        let entry = entry.expect("source entry is readable");
        let path = entry.path();
        if path.is_dir() {
            assert_no_sqlx_in_dir(path);
            continue;
        }
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("source file is readable");
        let module_path = ["sql", "x::"].concat();
        let import_path = ["use sql", "x"].concat();
        assert!(
            !source.contains(&module_path) && !source.contains(&import_path),
            "{} must stay sqlx-free",
            path.display()
        );
    }
}
