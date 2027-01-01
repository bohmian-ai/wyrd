//! Compiled-CLI journey for tenant gateway administration against a real server.

use assert_cmd::prelude::*;
use serde_json::{Value, json};
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use wyrd_testing::WyrdTestServer;
use wyrd_testing::server::TEST_GATEWAY_CREDENTIAL_BINDING;

/// Runs `wyrd gateway <args>` against `endpoint`, supplying `token` through
/// the installed credential resolver's `WYRD_ACCESS_TOKEN` environment input
/// with an empty configuration home and no competing credentials.
///
/// # Panics
/// Panics as [`gateway_env`] does.
fn gateway(endpoint: &str, token: &str, args: &[&str]) -> Output {
    gateway_env(endpoint, token, args, &[])
}

/// Runs [`gateway`] with `vars` added to the command's environment, the way
/// an administrator exports provider keys a document names.
///
/// # Panics
/// Panics when the empty configuration home cannot be created, the compiled
/// `wyrd` binary is missing, or the command cannot be run to completion.
fn gateway_env(endpoint: &str, token: &str, args: &[&str], vars: &[(&str, &str)]) -> Output {
    let empty_config = tempfile::tempdir().expect("empty config home");
    Command::cargo_bin("wyrd")
        .expect("wyrd binary")
        .arg("gateway")
        .args(args)
        .args(["--server", endpoint])
        .envs(vars.iter().copied())
        .env("WYRD_CONFIG_HOME", empty_config.path())
        .env("WYRD_ACCESS_TOKEN", token)
        .env_remove("WYRD_WORKLOAD_TOKEN")
        .env_remove("WYRD_TENANT")
        .env_remove("WYRD_API_KEY")
        .output()
        .expect("compiled gateway command runs")
}

/// A bearer token passed as an argument is refused before any request and is
/// never echoed.
#[test]
fn gateway_rejects_token_argument() {
    let output = Command::cargo_bin("wyrd")
        .expect("wyrd binary")
        .args(["gateway", "credential", "list", "--token", "secret-value"])
        .output()
        .expect("compiled gateway command runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(stderr.contains("unexpected argument '--token'"), "{stderr}");
    assert!(!stderr.contains("secret-value"));
}

/// Runs `wyrd gateway <args>` with `stdin` piped to the command, the shape a
/// tenant administrator uses to submit a managed secret without placing it in
/// process arguments or a checked-in document.
///
/// # Panics
///
/// Panics when the binary cannot be spawned, its stdin cannot be written, or
/// it does not exit.
fn gateway_stdin(endpoint: &str, token: &str, args: &[&str], stdin: &str) -> Output {
    let empty_config = tempfile::tempdir().expect("empty config home");
    let mut child = Command::cargo_bin("wyrd")
        .expect("wyrd binary")
        .arg("gateway")
        .args(args)
        .args(["--server", endpoint])
        .env("WYRD_CONFIG_HOME", empty_config.path())
        .env("WYRD_ACCESS_TOKEN", token)
        .env_remove("WYRD_WORKLOAD_TOKEN")
        .env_remove("WYRD_TENANT")
        .env_remove("WYRD_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("compiled gateway command spawns");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("submission writes");
    child.wait_with_output().expect("compiled command exits")
}

/// Asserts success and decodes stdout JSON, or `null` for an empty body.
fn ok_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "gateway command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&stdout).expect("stdout is JSON")
    }
}

/// Asserts failure and returns the structured problem from stderr.
fn problem(output: &Output) -> Value {
    assert!(!output.status.success(), "command unexpectedly succeeded");
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .expect("CLI emits structured problem JSON")
}

/// Writes one JSON request document and returns its path as a string.
fn document(dir: &Path, name: &str, value: &Value) -> String {
    let path = dir.join(name);
    std::fs::write(&path, value.to_string()).expect("document writes");
    path.display().to_string()
}

/// An administrator drives the credential, deployment, and capture lifecycle
/// through the compiled CLI and reads Gateway status, renewing a managed
/// credential's encryption without rotating it and including a Gemini
/// deployment declaring the `decisions` capability and an `OpenAI` one refused
/// for it; a reader is denied and a
/// referenced credential cannot be deleted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed CLI journey lane"]
async fn gateway_commands_manage_redacted_tenant_configuration() {
    // A first attempt at the body gets the source field's shape wrong. The
    // command refuses it, names the flag and the position, and repeats no part
    // of the document — the key the administrator just typed included.
    const MISTYPED: &str = "sk-live-cli-mistyped";
    const SUBMITTED: &str = "sk-live-cli-submission";
    const ROTATED: &str = "sk-live-cli-rotation";
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let endpoint = server.base_url().expect("server is bound").to_owned();
    let admin = server
        .bootstrap_user("cli-gateway-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let token = admin.jwt().expect("admin jwt").to_owned();
    let dir = tempfile::tempdir().expect("tempdir");

    let credential = document(
        dir.path(),
        "credential.json",
        &json!({
            "name": "primary",
            "provider": "openai",
            "source": {"environment": {"binding": TEST_GATEWAY_CREDENTIAL_BINDING}},
        }),
    );
    let created = ok_json(&gateway(
        &endpoint,
        &token,
        &["credential", "put", "--file", &credential],
    ));
    assert_eq!(created["state"], "active");
    let again = ok_json(&gateway(
        &endpoint,
        &token,
        &["credential", "put", "--file", &credential],
    ));
    assert_eq!(again["created_at"], created["created_at"]);
    assert_eq!(
        ok_json(&gateway(
            &endpoint,
            &token,
            &["credential", "get", "primary"]
        )),
        again
    );

    let deployment = document(
        dir.path(),
        "deployment.json",
        &json!({
            "name": "primary",
            "adapter": "openai",
            "auth": {"bearer": {"credential": "primary"}},
            "capabilities": ["chat_completions"],
        }),
    );
    ok_json(&gateway(
        &endpoint,
        &token,
        &["deployment", "put", "--file", &deployment],
    ));
    let listed = ok_json(&gateway(&endpoint, &token, &["deployment", "list"]));
    assert_eq!(listed.as_array().map(Vec::len), Some(1));

    // Gemini Decisions is an ordinary capability: a Gemini deployment
    // declares and reads it back, and an adapter that cannot serve it is
    // refused.
    ok_json(&gateway_stdin(
        &endpoint,
        &token,
        &["credential", "put", "--file", "-"],
        &json!({
            "name": "google",
            "provider": "gemini",
            "source": {"managed_secret": {"secret": "google-cli-key"}},
        })
        .to_string(),
    ));
    let decide = document(
        dir.path(),
        "decide.json",
        &json!({
            "name": "decide",
            "adapter": "gemini",
            "auth": {"api_key_header": {"header": "x-goog-api-key", "credential": "google"}},
            "capabilities": ["decisions"],
        }),
    );
    ok_json(&gateway(
        &endpoint,
        &token,
        &["deployment", "put", "--file", &decide],
    ));
    assert_eq!(
        ok_json(&gateway(
            &endpoint,
            &token,
            &["deployment", "get", "decide"]
        ))["capabilities"],
        json!(["decisions"])
    );
    let mismatched = document(
        dir.path(),
        "mismatched.json",
        &json!({
            "name": "mismatched",
            "adapter": "openai",
            "auth": {"bearer": {"credential": "primary"}},
            "capabilities": ["decisions"],
        }),
    );
    let refused = problem(&gateway(
        &endpoint,
        &token,
        &["deployment", "put", "--file", &mismatched],
    ));
    assert_eq!(
        (&refused["status"], &refused["code"]),
        (
            &json!(400),
            &json!("WYRD_GATEWAY_400_INVALID_CONFIGURATION")
        ),
        "{refused}"
    );
    ok_json(&gateway(
        &endpoint,
        &token,
        &["deployment", "delete", "decide"],
    ));
    ok_json(&gateway(
        &endpoint,
        &token,
        &["credential", "delete", "google"],
    ));

    let conflict = problem(&gateway(
        &endpoint,
        &token,
        &["credential", "delete", "primary"],
    ));
    assert_eq!(conflict["status"], 409, "{conflict}");

    ok_json(&gateway(
        &endpoint,
        &token,
        &["deployment", "delete", "primary"],
    ));
    ok_json(&gateway(
        &endpoint,
        &token,
        &["credential", "delete", "primary"],
    ));
    ok_json(&gateway(
        &endpoint,
        &token,
        &["credential", "delete", "primary"],
    ));
    let missing = problem(&gateway(
        &endpoint,
        &token,
        &["credential", "get", "primary"],
    ));
    assert_eq!(missing["status"], 404, "{missing}");

    let capture = document(
        dir.path(),
        "capture.json",
        &json!({"mode": "metadata", "payload_fields": []}),
    );
    let written = ok_json(&gateway(
        &endpoint,
        &token,
        &["capture-policy", "put", "--file", &capture],
    ));
    assert_eq!(
        ok_json(&gateway(&endpoint, &token, &["capture-policy", "get"])),
        written
    );

    // Status reads what enforcement holds: no catalog answers this server,
    // no quota is configured, and no call has been recorded.
    let status = ok_json(&gateway(&endpoint, &token, &["status"]));
    assert_eq!(status["catalog"]["source"], "genai-prices", "{status}");
    assert_eq!(status["catalog"]["state"], "unavailable", "{status}");
    assert_eq!(status["quotas"], json!([]), "{status}");
    assert_eq!(
        (
            &status["recording"]["staged"],
            &status["recording"]["dropped"]
        ),
        (&json!(0), &json!(0)),
        "{status}"
    );

    // A managed secret is submitted on stdin, rotated the same way, and is
    // never echoed by the command or the server's answer.
    let submission = |secret: &str| {
        json!({
            "name": "managed",
            "provider": "openai",
            "source": {"managed_secret": {"secret": secret}},
        })
        .to_string()
    };
    let submitted = gateway_stdin(
        &endpoint,
        &token,
        &["credential", "put", "--file", "-"],
        &submission(SUBMITTED),
    );
    let created = ok_json(&submitted);
    assert_eq!(created["source"], "managed_secret");
    assert_eq!(created["state"], "active");
    let rotated = gateway_stdin(
        &endpoint,
        &token,
        &["credential", "put", "--file", "-"],
        &submission(ROTATED),
    );
    let rotated_view = ok_json(&rotated);
    assert_eq!(rotated_view["created_at"], created["created_at"]);
    assert_ne!(rotated_view["rotated_at"], created["rotated_at"]);
    assert_eq!(
        ok_json(&gateway(
            &endpoint,
            &token,
            &["credential", "get", "managed"]
        ))["source"],
        "managed_secret"
    );
    let renewed = gateway(
        &endpoint,
        &token,
        &["credential", "renew-encryption", "managed"],
    );
    let renewed_view = ok_json(&renewed);
    assert_eq!(
        (&renewed_view["state"], &renewed_view["rotated_at"]),
        (&rotated_view["state"], &rotated_view["rotated_at"]),
        "renewing encryption keeps the credential and is not a rotation"
    );
    for (output, secret) in [
        (&submitted, SUBMITTED),
        (&rotated, ROTATED),
        (&renewed, ROTATED),
    ] {
        let diagnostics = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !diagnostics.contains(secret),
            "neither stream repeats the submitted value: {diagnostics}"
        );
    }

    let mistyped = gateway_stdin(
        &endpoint,
        &token,
        &["credential", "put", "--file", "-"],
        &json!({
            "name": "managed",
            "provider": "openai",
            "source": {"managed_secret": MISTYPED},
        })
        .to_string(),
    );
    assert!(!mistyped.status.success(), "a mistyped body is refused");
    let diagnostics = format!(
        "{}{}",
        String::from_utf8_lossy(&mistyped.stdout),
        String::from_utf8_lossy(&mistyped.stderr)
    );
    assert!(
        !diagnostics.contains(MISTYPED),
        "no stream repeats the submitted value: {diagnostics}"
    );
    assert!(diagnostics.contains("--file"), "{diagnostics}");
    assert!(
        diagnostics.contains("decode failed at line"),
        "{diagnostics}"
    );

    let reader = server
        .bootstrap_user("cli-gateway-reader", &[])
        .await
        .expect("reader bootstraps");
    let denied = problem(&gateway(
        &endpoint,
        reader.jwt().expect("reader jwt"),
        &["credential", "list"],
    ));
    assert_eq!(denied["status"], 403, "{denied}");
    let denied_status = problem(&gateway(
        &endpoint,
        reader.jwt().expect("reader jwt"),
        &["status"],
    ));
    assert_eq!(denied_status["status"], 403, "{denied_status}");
    server.shutdown().await.expect("test server shuts down");
}

/// One `deployment put` reads a single deployment or a list: a malformed,
/// empty, duplicated, or invalid list writes nothing; a server refusal stops
/// the run with ordered completed/failed/unattempted outcomes and earlier
/// writes kept; rerunning converges without deleting unnamed deployments; and
/// standard input carries a list the same way.
///
/// # Panics
/// Panics when the test server, a CLI run, or an assertion fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed CLI journey lane"]
async fn deployment_file_accepts_one_or_many() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let endpoint = server.base_url().expect("server is bound").to_owned();
    let admin = server
        .bootstrap_user("cli-deployment-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let token = admin.jwt().expect("admin jwt").to_owned();
    let dir = tempfile::tempdir().expect("tempdir");
    let credential = document(
        dir.path(),
        "credential.json",
        &json!({
            "name": "openai-key",
            "provider": "openai",
            "source": {"environment": {"binding": TEST_GATEWAY_CREDENTIAL_BINDING}},
        }),
    );
    ok_json(&gateway(
        &endpoint,
        &token,
        &["credential", "put", "--file", &credential],
    ));
    let entry = |name: &str, credential: &str| json!({"name": name, "adapter": "openai", "auth": {"bearer": {"credential": credential}}});
    let put = |file: &str| gateway(&endpoint, &token, &["deployment", "put", "--file", file]);
    let names = || {
        let mut names: Vec<String> = ok_json(&gateway(&endpoint, &token, &["deployment", "list"]))
            .as_array()
            .expect("deployments list")
            .iter()
            .map(|deployment| deployment["name"].as_str().expect("name").to_owned())
            .collect();
        names.sort();
        names
    };

    let invalid = json!({"name": "bad", "adapter": "openai", "auth": "none", "models": []});
    for (file, refused, expected) in [
        ("empty.json", json!([]), "a nonempty list of deployments"),
        (
            "duplicate.json",
            json!([entry("openai", "openai-key"), entry("openai", "openai-key")]),
            "[1] repeats an earlier name",
        ),
        (
            "invalid.json",
            json!([entry("openai", "openai-key"), invalid]),
            "[1].gateway field models is invalid",
        ),
    ] {
        let problem = problem(&put(&document(dir.path(), file, &refused)));
        assert_eq!(problem["status"], 400, "{problem}");
        assert!(problem.to_string().contains(expected), "{file}: {problem}");
    }
    assert!(names().is_empty(), "a refused file writes no entry");

    let partial = put(&document(
        dir.path(),
        "partial.json",
        &json!([
            entry("openai", "openai-key"),
            entry("missing", "absent-key"),
            entry("later", "openai-key"),
        ]),
    ));
    let refusal = problem(&partial);
    assert_eq!(
        serde_json::from_slice::<Value>(&partial.stdout).expect("stdout is the outcome list"),
        json!([
            {"name": "openai", "status": "completed"},
            {"name": "missing", "status": "failed", "code": refusal["code"]},
            {"name": "later", "status": "unattempted"},
        ])
    );
    assert_eq!(names(), ["openai"], "earlier writes stay committed");

    let fixed = document(
        dir.path(),
        "fixed.json",
        &json!([
            entry("openai", "openai-key"),
            entry("missing", "openai-key"),
            entry("later", "openai-key"),
        ]),
    );
    for _ in 0..2 {
        assert_eq!(
            ok_json(&put(&fixed)),
            json!([
                {"name": "openai", "status": "completed"},
                {"name": "missing", "status": "completed"},
                {"name": "later", "status": "completed"},
            ])
        );
        assert_eq!(names(), ["later", "missing", "openai"], "reruns converge");
    }

    let single = ok_json(&put(&document(
        dir.path(),
        "single.json",
        &entry("openai", "openai-key"),
    )));
    assert_eq!(
        single["name"], "openai",
        "one object answers with the deployment"
    );
    let piped = gateway_stdin(
        &endpoint,
        &token,
        &["deployment", "put", "--file", "-"],
        &json!([entry("piped", "openai-key")]).to_string(),
    );
    assert_eq!(
        ok_json(&piped),
        json!([{"name": "piped", "status": "completed"}])
    );
    assert_eq!(
        names(),
        ["later", "missing", "openai", "piped"],
        "names absent from a file are never deleted"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A composite document naming a local environment variable applies the
/// credential and its deployments in one request: unresolvable or malformed
/// documents are refused before any request, a server refusal of a later
/// deployment commits nothing, a valid document commits together with only
/// redacted output, and reapplying converges.
///
/// # Panics
/// Panics when the test server or admin cannot be prepared, a document cannot
/// be written, a command's output is not the expected JSON or problem, any
/// output discloses the key, or a refusal leaves a resource behind.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed CLI journey lane"]
async fn deployment_document_applies_local_environment() {
    /// Process environment variable the documents' `local_env` source names.
    const VARIABLE: &str = "WYRD_JOURNEY_OPENAI_KEY";
    /// Provider key value that must never appear in any command output.
    const SECRET: &str = "sk-live-local-env-sentinel";
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let endpoint = server.base_url().expect("server is bound").to_owned();
    let admin = server
        .bootstrap_user("cli-apply-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let token = admin.jwt().expect("admin jwt").to_owned();
    let dir = tempfile::tempdir().expect("tempdir");
    let entry = |name: &str, credential: &str| json!({"name": name, "adapter": "openai", "auth": {"bearer": {"credential": credential}}});
    let local = |variable: &str| json!({"name": "openai-key", "provider": "openai", "source": {"local_env": variable}});
    let apply = |file: &str, vars: &[(&str, &str)]| {
        gateway_env(
            &endpoint,
            &token,
            &["deployment", "put", "--file", file],
            vars,
        )
    };
    let listed = |resource: &str| {
        let mut names: Vec<String> = ok_json(&gateway(&endpoint, &token, &[resource, "list"]))
            .as_array()
            .expect("list")
            .iter()
            .map(|item| item["name"].as_str().expect("name").to_owned())
            .collect();
        names.sort();
        names
    };
    let quiet = |output: &Output| {
        let rendered = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !rendered.contains(SECRET),
            "output discloses the key: {rendered}"
        );
    };

    for (file, refused, vars, expected) in [
        (
            "unset.json",
            json!({"credentials": [local(VARIABLE)], "deployments": [entry("openai", "openai-key")]}),
            &[][..],
            "unset or empty environment variable",
        ),
        (
            "blank.json",
            json!({"credentials": [local(VARIABLE)], "deployments": [entry("openai", "openai-key")]}),
            &[(VARIABLE, "  ")][..],
            "unset or empty environment variable",
        ),
        (
            "shell.json",
            json!({"credentials": [local("$(cat key)")], "deployments": [entry("openai", "openai-key")]}),
            &[(VARIABLE, SECRET)][..],
            "must be an environment variable name",
        ),
        (
            "unused.json",
            json!({"credentials": [local(VARIABLE)], "deployments": [entry("openai", "other-key")]}),
            &[(VARIABLE, SECRET)][..],
            "not referenced by a submitted deployment",
        ),
        (
            "empty.json",
            json!({"deployments": []}),
            &[][..],
            "must list at least one deployment",
        ),
    ] {
        let output = apply(&document(dir.path(), file, &refused), vars);
        quiet(&output);
        let problem = problem(&output);
        assert_eq!(problem["status"], 400, "{file}: {problem}");
        assert!(problem.to_string().contains(expected), "{file}: {problem}");
    }
    assert!(
        listed("credential").is_empty() && listed("deployment").is_empty(),
        "local refusals send nothing"
    );

    let output = apply(
        &document(
            dir.path(),
            "partial.json",
            &json!({
                "credentials": [local(VARIABLE)],
                "deployments": [entry("openai", "openai-key"), entry("missing", "absent-key")],
            }),
        ),
        &[(VARIABLE, SECRET)],
    );
    quiet(&output);
    assert_eq!(
        problem(&output)["code"],
        "WYRD_GATEWAY_400_INVALID_CONFIGURATION"
    );
    assert!(
        listed("credential").is_empty() && listed("deployment").is_empty(),
        "a refused document commits nothing"
    );

    let file = document(
        dir.path(),
        "gateway.json",
        &json!({
            "credentials": [local(VARIABLE)],
            "deployments": [entry("openai", "openai-key"), entry("openai-backup", "openai-key")],
        }),
    );
    assert!(
        !std::fs::read_to_string(&file)
            .expect("document")
            .contains(SECRET)
    );
    for _ in 0..2 {
        let output = apply(&file, &[(VARIABLE, SECRET)]);
        quiet(&output);
        let applied = ok_json(&output);
        assert_eq!(
            applied["credentials"][0]["source"], "managed_secret",
            "{applied}"
        );
        assert_eq!(applied["deployments"][1]["name"], "openai-backup");
        assert_eq!(listed("credential"), ["openai-key"]);
        assert_eq!(
            listed("deployment"),
            ["openai", "openai-backup"],
            "reapplying converges"
        );
    }
    server.shutdown().await.expect("test server shuts down");
}

/// Administration of one built-in provider through the built-in form of
/// `wyrd gateway deployment put`, with the process environment each run gets.
struct BuiltInPut<'a> {
    /// Built-in adapter the command puts.
    adapter: &'a str,
    /// Server the command administers.
    endpoint: &'a str,
    /// Administrator's access token.
    token: &'a str,
}

impl BuiltInPut<'_> {
    /// Process environment variable the command is told to read.
    const VARIABLE: &'static str = "WYRD_JOURNEY_BUILT_IN_KEY";

    /// Puts deployment `name` serving `models` with `credential`, whose key is
    /// `key` when given.
    ///
    /// # Panics
    /// Panics when the command cannot run or its output discloses `key`.
    fn run(&self, name: &str, models: &[&str], credential: &str, key: Option<&str>) -> Output {
        let mut args = vec!["deployment", "put", name, "--adapter", self.adapter];
        for model in models {
            args.extend(["--model", model]);
        }
        args.extend(["--key-name", credential, "--key-env", Self::VARIABLE]);
        let vars: Vec<_> = key.map(|key| (Self::VARIABLE, key)).into_iter().collect();
        let output = gateway_env(self.endpoint, self.token, &args, &vars);
        let shown = [&output.stdout[..], &output.stderr[..]].concat();
        let shown = String::from_utf8_lossy(&shown);
        assert!(
            key.is_none_or(|key| key.trim().is_empty() || !shown.contains(key)),
            "output discloses the key: {shown}"
        );
        output
    }

    /// Every stored credential, deployment and policy.
    ///
    /// # Panics
    /// Panics when a read fails.
    fn state(&self) -> Vec<Value> {
        [
            ["credential", "list"],
            ["deployment", "list"],
            ["governance-policy", "get"],
            ["fallback-policy", "get"],
        ]
        .iter()
        .map(|args| ok_json(&gateway(self.endpoint, self.token, args)))
        .collect()
    }
}

/// The same command configures Grok beside what `other` administers, refusing
/// the other built-in's credential and changing nothing already stored.
///
/// # Panics
/// Panics when output discloses the key, the other credential is accepted, or
/// stored state differs.
fn assert_grok_is_put_beside(other: &BuiltInPut<'_>) {
    let put = BuiltInPut {
        adapter: "grok",
        ..*other
    };
    let before = put.state();
    let key = Some("sk-grok-first");
    let crossed = problem(&put.run("grok", &["grok-4.7"], "deepseek-key", key));
    assert!(crossed.to_string().contains("provider"), "{crossed}");
    assert_eq!(put.state(), before, "nothing changed");

    let applied = ok_json(&put.run("grok", &["grok-4.7"], "grok-key", key));
    let stored = json!({"name": "grok", "adapter": "grok", "access": "open",
        "auth": {"bearer": {"credential": "grok-key"}}, "models": ["grok-4.7"]});
    assert_eq!(applied["deployments"], json!([stored]));
    assert_eq!(applied["credentials"][0]["provider"], "builtin:grok");
    let mut after = put.state();
    for list in &mut after[..2] {
        let items = list.as_array_mut().expect("list");
        items.retain(|item| item["name"] != "grok" && item["name"] != "grok-key");
    }
    assert_eq!(after, before, "everything stored earlier is kept");
}

/// One command configures `DeepSeek` beside a tenant's own `deepseek`
/// credential: a missing key, an invalid deployment, a credential the custom
/// endpoint uses and a deployment name it holds are refused without changing
/// anything, success stores only the redacted pair, and rotating keeps the
/// access an administrator had restricted. Grok is then put the same way.
///
/// # Panics
/// Panics when the server or admin cannot be prepared, output discloses the
/// key, or stored state differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed CLI journey lane"]
async fn built_in_deployment_is_put_without_a_document() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let admin = server
        .bootstrap_user("cli-built-in-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let token = admin.jwt().expect("admin jwt").to_owned();
    let put = BuiltInPut {
        adapter: "deepseek",
        endpoint: server.base_url().expect("server is bound"),
        token: &token,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let apply = |value: &Value| {
        let file = document(dir.path(), "apply.json", value);
        let args = ["deployment", "put", "--file", &file];
        ok_json(&gateway(put.endpoint, put.token, &args))
    };
    apply(&json!({
        "credentials": [{"name": "own-key", "provider": "deepseek",
            "source": {"managed_secret": {"secret": "sk-own"}}}],
        "deployments": [{"name": "deepseek-own",
            "adapter": {"openai_compatible": {"base_url": "https://deepseek.acme.example/v1"}},
            "auth": {"bearer": {"credential": "own-key"}}, "models": ["deepseek-flash"]}],
    }));
    let before = put.state();

    let flash = &["deepseek-flash"][..];
    let twice = &["deepseek-flash", "deepseek-flash"][..];
    let key = Some("sk-deepseek-first");
    for (name, models, credential, key, expected) in [
        ("deepseek", flash, "deepseek-key", None, "unset or empty"),
        (
            "deepseek",
            flash,
            "deepseek-key",
            Some(" "),
            "unset or empty",
        ),
        (
            "deepseek",
            twice,
            "deepseek-key",
            key,
            "must not list a model twice",
        ),
        (
            "deepseek-own",
            flash,
            "deepseek-key",
            key,
            "use --file to change one",
        ),
        ("deepseek", flash, "own-key", key, "provider"),
    ] {
        let problem = problem(&put.run(name, models, credential, key));
        assert!(problem.to_string().contains(expected), "{problem}");
        assert_eq!(put.state(), before, "{expected}: nothing changed");
    }

    let applied = ok_json(&put.run("deepseek", flash, "deepseek-key", key));
    let stored = json!({"name": "deepseek", "adapter": "deepseek", "access": "open",
        "auth": {"bearer": {"credential": "deepseek-key"}}, "models": flash});
    assert_eq!(applied["deployments"], json!([stored]));
    assert_eq!(applied["credentials"][0]["provider"], "builtin:deepseek");
    assert_eq!(applied["credentials"][0]["source"], "managed_secret");
    let after = put.state();
    let names = |state: &Value| -> Vec<Value> {
        let items = state.as_array().expect("list").iter();
        items.map(|item| item["name"].clone()).collect()
    };
    assert_eq!(names(&after[0]), ["deepseek-key", "own-key"]);
    assert_eq!(names(&after[1]), ["deepseek", "deepseek-own"]);
    assert_eq!(after[0][1], before[0][0], "the custom credential is kept");
    assert_eq!(after[1][1], before[1][0], "the custom deployment is kept");
    assert_eq!(after[2..], before[2..], "no price or policy is written");

    let mut restricted = stored.clone();
    restricted["access"] = json!("granted");
    restricted["capabilities"] = json!(["chat_completions"]);
    apply(&json!({"deployments": [restricted]}));
    let rotated = ok_json(&put.run(
        "deepseek",
        flash,
        "deepseek-key",
        Some("sk-deepseek-second"),
    ));
    assert_eq!(rotated["name"], "deepseek-key");
    let after = put.state();
    assert_eq!(after[1][0], restricted, "rotation keeps the restriction");
    let refused = problem(&put.run("deepseek", &["deepseek-other"], "deepseek-key", key));
    assert!(
        refused.to_string().contains("use --file to change one"),
        "{refused}"
    );
    assert_eq!(put.state(), after, "a differing rerun changes nothing");
    assert_grok_is_put_beside(&put);
    server.shutdown().await.expect("server shuts down");
}

/// Mistral and Meta are each configured by one command, beside a tenant
/// provider of the same name and then beside each other. A missing key and a
/// credential the custom or the other built-in deployment uses are refused without
/// changing anything, and success adds only the redacted pair.
///
/// # Panics
/// Panics when the server or admin cannot be prepared, output discloses a key,
/// or stored state differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed CLI journey lane"]
async fn mistral_and_meta_are_put_without_a_document() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let admin = server
        .bootstrap_user("cli-chat-suppliers-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let token = admin.jwt().expect("admin jwt").to_owned();
    let endpoint = server.base_url().expect("server is bound");
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["mistral", "meta"] {
        let own = json!({
            "credentials": [{"name": format!("own-{name}"), "provider": name,
                "source": {"managed_secret": {"secret": "sk-own"}}}],
            "deployments": [{"name": format!("{name}-own"),
                "adapter": {"openai_compatible": {"base_url": "https://models.acme.example/v1"}},
                "auth": {"bearer": {"credential": format!("own-{name}")}}}],
        });
        let file = document(dir.path(), "own.json", &own);
        let args = ["deployment", "put", "--file", &file];
        ok_json(&gateway(endpoint, &token, &args));
    }

    let mut foreign = vec!["own-mistral", "own-meta"];
    for (adapter, model) in [("mistral", "mistral-large-4-0"), ("meta", "muse-spark-1.3")] {
        let put = BuiltInPut {
            endpoint,
            token: &token,
            adapter,
        };
        let key_name = format!("{adapter}-key");
        let key = Some("sk-supplier-first");
        let before = put.state();
        let missing = problem(&put.run(adapter, &[model], &key_name, None));
        assert!(missing.to_string().contains("unset or empty"), "{missing}");
        for credential in &foreign {
            let crossed = problem(&put.run(adapter, &[model], credential, key));
            assert!(crossed.to_string().contains("provider"), "{crossed}");
        }
        assert_eq!(put.state(), before, "{adapter}: nothing changed");

        let applied = ok_json(&put.run(adapter, &[model], &key_name, key));
        let deployment = json!({"name": adapter, "adapter": adapter, "access": "open",
            "auth": {"bearer": {"credential": key_name}}, "models": [model]});
        assert_eq!(applied["deployments"], json!([deployment]));
        let credential = &applied["credentials"][0];
        assert_eq!(credential["provider"], format!("builtin:{adapter}"));
        assert_eq!(credential["source"], "managed_secret");
        let after = put.state();
        for (index, added) in [(0, credential), (1, &deployment)] {
            let (stored, earlier) = (&after[index], &before[index]);
            let kept: Vec<&Value> = stored
                .as_array()
                .expect("list")
                .iter()
                .filter(|item| *item != added)
                .collect();
            let earlier: Vec<&Value> = earlier.as_array().expect("list").iter().collect();
            assert_eq!(kept, earlier, "{adapter}: earlier entries are kept");
        }
        assert_eq!(after[2..], before[2..], "no price or policy is written");
        foreign.push("mistral-key");
    }
    server.shutdown().await.expect("server shuts down");
}
