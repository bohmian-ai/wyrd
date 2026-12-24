use std::collections::BTreeSet;

use super::WyrdTestServer;

/// Published Python stub of `wyrd.testing`, which Python callers see.
const PYTHON_STUB: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../sdks/wyrd-sdk-python/python/wyrd/testing/__init__.pyi"
));

/// Generated TypeScript declaration of `@wyrd/testing`.
const TYPESCRIPT_DECLARATION: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../sdks/wyrd-sdk-ts/testing/native.d.cts"
));

/// The Python controls TESTING.md sanctions: the six every SDK shares,
/// in the Rust order, then the Python-only hooks.
const PYTHON_CONTROLS: [&str; 8] = [
    "flush_bifrost",
    "wait_for_baseline",
    "make_binding_due",
    "hold_publications",
    "occupy_hosted_memory",
    "wait_for_hosted_waiters",
    "project_usage",
    "remove_settled_execution_row",
];

/// The shared controls in TypeScript's camelCase projection, then the
/// TypeScript-only hooks TESTING.md sanctions.
const TYPESCRIPT_CONTROLS: [&str; 11] = [
    "flushBifrost",
    "waitForBaseline",
    "makeBindingDue",
    "holdPublications",
    "occupyHostedMemory",
    "waitForHostedWaiters",
    "projectUsage",
    "backdateUsagePricing",
    "withdrawPlatformPermission",
    "removeSettledExecutionRow",
    "bifrostReadDecisionCount",
];

/// Python members that start, address, or credential the server and so
/// neither steer nor inspect its state.
const PYTHON_SETUP: [&str; 26] = [
    "__init__",
    "__enter__",
    "__exit__",
    "base_url",
    "grpc_url",
    "api_key",
    "tenant_id",
    "tenant_slug",
    "access_token",
    "bootstrap_service",
    "bootstrap_user",
    "credential_registered_service",
    "scoped_api_key",
    "revoke_scoped_role",
    "seed_tenant",
    "bootstrap_service_in_tenant",
    "activate_human_sso",
    "save_human_login",
    "expire_saved_login",
    "saved_login_is_stale",
    "revoke_saved_login",
    "tenant_admin_key",
    "bootstrap_user_key",
    "bootstrap_password_user_key",
    "bootstrap_password_user_key_in_tenant",
    "seed_user_keys",
];

/// TypeScript members that start, address, or credential the server.
const TYPESCRIPT_SETUP: [&str; 27] = [
    "baseUrl",
    "grpcUrl",
    "token",
    "tableFqn",
    "tenantSlug",
    "githubApp",
    "apiKey",
    "cardRef",
    "bootstrapService",
    "bootstrapUser",
    "scopedApiKey",
    "seedTenant",
    "bootstrapServiceInTenant",
    "credentialRegisteredService",
    "activateHumanSso",
    "saveHumanLogin",
    "expireSavedLogin",
    "savedLoginIsStale",
    "revokeSavedLogin",
    "shutdown",
    "tenantAdminKey",
    "bootstrapUserKey",
    "bootstrapPasswordUserKey",
    "bootstrapPasswordUserKeyInTenant",
    "seedUserKeys",
    "initializePlatformRoot",
    "staleConsoleProof",
];

/// Member names declared in the body of `class` in `source`.
///
/// The body runs from the `header` line to the first following line that
/// is not indented, blank, or a doc line; `member` extracts a name from
/// one indented line, or `None` for a line that declares nothing.
fn members(source: &str, header: &str, member: impl Fn(&str) -> Option<&str>) -> BTreeSet<String> {
    source
        .lines()
        .skip_while(|line| !line.starts_with(header))
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with(' '))
        .filter_map(&member)
        .map(str::to_owned)
        .collect()
}

/// Name of a method or property a Python stub line declares at class depth.
fn python_member(line: &str) -> Option<&str> {
    line.strip_prefix("    def ")
        .and_then(|rest| rest.split('(').next())
}

/// Name of a method or getter a napi declaration line declares.
fn typescript_member(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("  ")?;
    if rest.starts_with([' ', '/', '*']) {
        return None;
    }
    let rest = rest.strip_prefix("get ").unwrap_or(rest);
    rest.split('(').next()
}

/// Assert `declared` is exactly `controls` plus members of `setup`.
fn assert_only_controls(
    language: &str,
    declared: &BTreeSet<String>,
    controls: &[&str],
    setup: &[&str],
) {
    for control in controls {
        assert!(
            declared.contains(*control),
            "{language} WyrdTestServer must document `{control}`"
        );
    }
    let hooks: Vec<_> = declared
        .iter()
        .filter(|name| !controls.contains(&name.as_str()) && !setup.contains(&name.as_str()))
        .collect();
    assert!(
        hooks.is_empty(),
        "{language} WyrdTestServer exposes test hooks outside the sanctioned controls: {hooks:?}"
    );
}

/// Rust, Python, and TypeScript test servers expose `flush_bifrost`,
/// `wait_for_baseline`, `make_binding_due`, `hold_publications`,
/// `occupy_hosted_memory`, and `wait_for_hosted_waiters`; the Python and
/// TypeScript projections add only the language hooks TESTING.md
/// sanctions and expose no other hook that steers or inspects server
/// state.
///
/// # Panics
/// Panics when a Rust control is not the named `WyrdTestServer` method, or
/// a Python or TypeScript projection misses one of its sanctioned controls
/// or exposes any member beyond them and its setup surface.
#[test]
fn public_controls_are_the_sanctioned_operations() {
    let rust_controls = [
        std::any::type_name_of_val(&WyrdTestServer::flush_bifrost),
        std::any::type_name_of_val(&WyrdTestServer::wait_for_baseline),
        std::any::type_name_of_val(&WyrdTestServer::make_binding_due),
        std::any::type_name_of_val(&WyrdTestServer::hold_publications),
        std::any::type_name_of_val(&WyrdTestServer::occupy_hosted_memory),
        std::any::type_name_of_val(&WyrdTestServer::wait_for_hosted_waiters),
    ];
    for (path, control) in rust_controls.iter().zip(PYTHON_CONTROLS) {
        assert!(
            path.ends_with(&format!("WyrdTestServer::{control}")),
            "Rust control {path} must be `WyrdTestServer::{control}`"
        );
    }
    assert_only_controls(
        "Python",
        &members(PYTHON_STUB, "class WyrdTestServer", python_member),
        &PYTHON_CONTROLS,
        &PYTHON_SETUP,
    );
    assert_only_controls(
        "TypeScript",
        &members(
            TYPESCRIPT_DECLARATION,
            "export declare class NativeWyrdTestServer",
            typescript_member,
        ),
        &TYPESCRIPT_CONTROLS,
        &TYPESCRIPT_SETUP,
    );
}
