//! `vala-verify-agent` integration target.
//!
//! Every integration test of this crate links into this one binary so the
//! crate's dependency cone is linked once. Each submodule owns one behavior
//! of the Agent adapter, driven through the real evaluation graph where a
//! case needs one; nextest selects a behavior with
//! `-E 'test(/^<module>::/)'`.

mod citations;
mod media;
mod sessions;
mod support;
mod tool_budget;
mod tool_settlement;
mod tools;
mod verdicts;
