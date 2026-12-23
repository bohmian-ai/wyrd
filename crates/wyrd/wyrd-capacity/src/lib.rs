//! Out-of-process capacity benchmark harness and shared experiment plumbing.
//!
//! Owns the release-server launcher ([`release_server`]), experiment runner
//! ([`experiment`]), CPU/heap profiler plumbing ([`profile`]), measurement
//! windows and timing populations ([`capacity`]), and server-free local
//! gateway upstream fixtures ([`gateway_upstream`]).
//!
//! Deliberately depends only on client and harness crates — never on
//! `wyrd-server`, any `bifrost-*` crate, or any `test-support` feature — so
//! `mise run bench:build` compiles `wyrd-server` and `capacity` in one uniform
//! build with zero feature unification into the measured server binary.

pub mod capacity;
pub mod experiment;
pub use wyrd_dev_fixtures::gateway_upstream;
pub mod profile;
pub mod release_server;
