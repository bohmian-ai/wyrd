//! Configures cdylib-only `PyO3` extension-module linker arguments.

/// Emits extension-module linker arguments scoped to the `cdylib` target so
/// ordinary workspace dependencies never inherit Python-specific flags.
fn main() {
    #[cfg(feature = "python")]
    pyo3_build_config::add_extension_module_link_args();
}
