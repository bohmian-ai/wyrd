//! `PyO3` bootstrap module for the Python Wyrd package.
//!
//! Every item is gated on the crate's `python` feature: selecting the crate
//! without it compiles an empty library and never activates `PyO3` or an
//! owner crate's Python boundary.

#[cfg(feature = "python")]
/// Saved queries, charts and dashboards.
mod analytics;
#[cfg(feature = "bench")]
mod benchmark;
#[cfg(feature = "python")]
mod bifrost;
#[cfg(feature = "python")]
mod cli;
#[cfg(feature = "python")]
mod client;
#[cfg(feature = "python")]
mod experiment;
#[cfg(feature = "python")]
mod gateway_admin;
/// `PyO3` boundary for the tenant GitHub connection handle.
#[cfg(feature = "python")]
mod github;
#[cfg(feature = "python")]
mod observe;
#[cfg(feature = "python")]
mod operators;
#[cfg(feature = "python")]
/// `wyrd.auth`: the Python projection of the tenant principal handle.
mod principals;
#[cfg(feature = "python")]
mod prompt;
/// `PyO3` boundary for the browser RUM handle.
#[cfg(feature = "python")]
mod rum;
#[cfg(feature = "python")]
mod state;
#[cfg(feature = "testing")]
mod testing;
#[cfg(feature = "testing")]
mod testing_cli;
#[cfg(feature = "python")]
mod trace;
/// `PyO3` boundary for the tenant usage handle.
#[cfg(feature = "python")]
mod usage;
#[cfg(feature = "python")]
mod verify;

#[cfg(feature = "python")]
use pyo3::prelude::*;
#[cfg(feature = "python")]
use pyo3::types::PyModule;

/// Native extension entry point mounted as `wyrd._wyrd`.
///
/// The aggregator creates each public submodule and delegates registration to
/// its owning Rust crate; it contains no client behavior or duplicate Card
/// logic. The state submodule is the native owner for offline bundle loading.
///
/// # Errors
///
/// Returns a Python error when a native submodule cannot be allocated,
/// registered, or inserted into `sys.modules`, including failures reported by
/// an owning crate's registration function.
#[cfg(feature = "python")]
#[pymodule]
fn _wyrd(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    wyrd_utils::py::register_wyrd_error_exception(m)?;
    cli::register_entrypoint(m)?;
    bifrost::register_timestamp_format(m)?;
    verify::definitions::register_verdict_transform(m)?;

    wyrd_cards::register(py, m)?;
    state::register_cards(&m.getattr("cards")?.cast_into()?)?;
    register_submodule(py, "wyrd._wyrd.cards", &m.getattr("cards")?.cast_into()?)?;

    let state = PyModule::new(py, "state")?;
    state.setattr(
        "__doc__",
        "Offline, fully hydrated Wyrd Card graph. Load a complete local Service bundle without a registry or network; typed holders are shared across aliases, and artifact descriptors expose confined local paths without reading payload bytes.",
    )?;
    state::register_state(&state)?;
    m.add_submodule(&state)?;
    register_submodule(py, "wyrd._wyrd.state", &state)?;

    wyrd_config::register(py, m)?;
    register_submodule(py, "wyrd._wyrd.config", &m.getattr("config")?.cast_into()?)?;
    register_submodule(
        py,
        "wyrd._wyrd.cards.data",
        &m.getattr("cards")?.getattr("data")?.cast_into()?,
    )?;
    register_submodule(
        py,
        "wyrd._wyrd.cards.model",
        &m.getattr("cards")?.getattr("model")?.cast_into()?,
    )?;
    register_submodule(
        py,
        "wyrd._wyrd.cards.prompt",
        &m.getattr("cards")?.getattr("prompt")?.cast_into()?,
    )?;
    register_submodule(
        py,
        "wyrd._wyrd.cards.agent",
        &m.getattr("cards")?.getattr("agent")?.cast_into()?,
    )?;

    let prompt = PyModule::new(py, "prompt")?;
    prompt::register(&prompt)?;
    m.add_submodule(&prompt)?;
    register_submodule(py, "wyrd._wyrd.prompt", &prompt)?;

    let cli = PyModule::new(py, "cli")?;
    cli::register(&cli)?;
    m.add_submodule(&cli)?;
    register_submodule(py, "wyrd._wyrd.cli", &cli)?;

    let client = PyModule::new(py, "client")?;
    client::register_client(&client)?;
    m.add_submodule(&client)?;
    register_submodule(py, "wyrd._wyrd.client", &client)?;

    let bifrost = PyModule::new(py, "bifrost")?;
    bifrost::register_bifrost(&bifrost)?;
    m.add_submodule(&bifrost)?;
    register_submodule(py, "wyrd._wyrd.bifrost", &bifrost)?;

    let experiment = PyModule::new(py, "experiment")?;
    experiment::register_experiment(&experiment)?;
    m.add_submodule(&experiment)?;
    register_submodule(py, "wyrd._wyrd.experiment", &experiment)?;

    let gateway_admin = PyModule::new(py, "gateway_admin")?;
    gateway_admin::register_gateway_admin(&gateway_admin)?;
    m.add_submodule(&gateway_admin)?;
    register_submodule(py, "wyrd._wyrd.gateway_admin", &gateway_admin)?;

    let observe = PyModule::new(py, "observe")?;
    observe::register_run(&observe)?;
    m.add_submodule(&observe)?;
    register_submodule(py, "wyrd._wyrd.observe", &observe)?;

    let verify = PyModule::new(py, "verify")?;
    verify::register(&verify)?;
    m.add_submodule(&verify)?;
    register_submodule(py, "wyrd._wyrd.verify", &verify)?;

    let analytics = PyModule::new(py, "analytics")?;
    analytics::register(&analytics)?;
    m.add_submodule(&analytics)?;
    register_submodule(py, "wyrd._wyrd.analytics", &analytics)?;

    let operators = PyModule::new(py, "operators")?;
    operators::register(&operators)?;
    m.add_submodule(&operators)?;
    register_submodule(py, "wyrd._wyrd.operators", &operators)?;

    let github = PyModule::new(py, "github")?;
    github::register(&github)?;
    m.add_submodule(&github)?;
    register_submodule(py, "wyrd._wyrd.github", &github)?;

    let rum = PyModule::new(py, "rum")?;
    rum::register(&rum)?;
    m.add_submodule(&rum)?;
    register_submodule(py, "wyrd._wyrd.rum", &rum)?;
    let usage = PyModule::new(py, "usage")?;
    usage::register(&usage)?;
    m.add_submodule(&usage)?;
    register_submodule(py, "wyrd._wyrd.usage", &usage)?;

    let principals = PyModule::new(py, "auth")?;
    principals::register(&principals)?;
    m.add_submodule(&principals)?;
    register_submodule(py, "wyrd._wyrd.auth", &principals)?;

    #[cfg(feature = "bench")]
    {
        let benchmark = PyModule::new(py, "_benchmark")?;
        benchmark::register(&benchmark)?;
        m.add_submodule(&benchmark)?;
        register_submodule(py, "wyrd._wyrd._benchmark", &benchmark)?;
    }

    #[cfg(feature = "testing")]
    {
        let testing = PyModule::new(py, "testing")?;
        testing::register(&testing)?;
        m.add_submodule(&testing)?;
        register_submodule(py, "wyrd._wyrd.testing", &testing)?;
        let testing_cli = PyModule::new(py, "cli")?;
        testing_cli::register(&testing_cli)?;
        testing.add_submodule(&testing_cli)?;
        register_submodule(py, "wyrd._wyrd.testing.cli", &testing_cli)?;
    }

    Ok(())
}

/// Publishes one already-populated native submodule under its dotted import name.
///
/// Inserting into `sys.modules` lets `import wyrd._wyrd.<name>` resolve the
/// submodule the aggregator created instead of searching for a separate
/// extension file. It replaces any existing entry with the same name.
///
/// # Errors
///
/// Returns a Python error when `sys` cannot be imported or `sys.modules`
/// rejects the insertion.
#[cfg(feature = "python")]
fn register_submodule(py: Python<'_>, name: &str, module: &Bound<'_, PyModule>) -> PyResult<()> {
    let sys = py.import("sys")?;
    sys.getattr("modules")?.set_item(name, module)
}
