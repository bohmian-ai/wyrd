//! CLI Card lifecycle journeys.

use assert_cmd::prelude::*;
use base64::Engine;
use serde_json::Error as JsonError;
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::BTreeSet;
use std::io::Error as IoError;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use wyrd_client::cards::Cards;
use wyrd_client::state::WyrdState;
use wyrd_spec::card::verifier::Check;
use wyrd_spec::error::WyrdError;
use wyrd_spec::reference::{CardRef, unresolved_card_ref_paths};
use wyrd_storage::settings::{BackendConfig, StorageSettings};
use wyrd_testing::WyrdTestServer;

fn run_cli(arguments: &[&str]) -> Output {
    run_cli_with_token(arguments, None)
}

/// Run `arguments` on the isolated [`cli_command`] as the optional bearer
/// `token`, capturing both streams.
///
/// # Panics
/// Panics when the `wyrd` binary cannot be built or started.
fn run_cli_with_token(arguments: &[&str], token: Option<&str>) -> Output {
    cli_command(token)
        .args(arguments)
        .output()
        .expect("wyrd command runs")
}

/// Build the isolated `wyrd` command every Card journey runs: an empty
/// configuration home, the optional bearer `token`, and no ambient credential
/// or log selection.
///
/// # Panics
/// Panics when the `wyrd` binary cannot be built.
fn cli_command(token: Option<&str>) -> Command {
    let mut command = Command::cargo_bin("wyrd").expect("wyrd binary builds");
    let empty_config =
        std::env::temp_dir().join(format!("wyrd-cli-empty-config-{}", std::process::id()));
    command.env("WYRD_CONFIG_HOME", empty_config);
    if let Some(token) = token {
        command.env("WYRD_ACCESS_TOKEN", token);
    } else {
        command.env_remove("WYRD_ACCESS_TOKEN");
    }
    command
        .env_remove("WYRD_WORKLOAD_TOKEN")
        .env_remove("WYRD_TENANT")
        .env_remove("WYRD_API_KEY")
        .env_remove("RUST_LOG");
    command
}

async fn run_cli_owned_with_token(arguments: Vec<String>, token: Option<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        let arguments = arguments.iter().map(String::as_str).collect::<Vec<_>>();
        run_cli_with_token(&arguments, token.as_deref())
    })
    .await
    .expect("CLI subprocess joins")
}

async fn run_cli_owned(arguments: Vec<String>) -> Output {
    run_cli_owned_with_token(arguments, None).await
}

macro_rules! run_cli_async_with_token {
    ($token:expr, $($argument:expr),* $(,)?) => {
        run_cli_owned_with_token(
            vec![$($argument.to_owned()),*],
            Some($token.to_owned()),
        )
        .await
    };
}

macro_rules! run_cli_async {
    ($($argument:expr),* $(,)?) => {
        run_cli_owned(vec![$($argument.to_owned()),*]).await
    };
}

/// Writes the `cli-prompt` Prompt Card and its declared text artifact into
/// `temp` and returns the Card's path.
///
/// # Panics
/// Panics when a file cannot be written.
fn write_prompt(temp: &TempDir) -> std::path::PathBuf {
    let artifact = b"cli-card-artifact";
    let digest = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(artifact));
    std::fs::write(temp.path().join("prompt.txt"), artifact).expect("artifact writes");
    let path = temp.path().join("prompt.yaml");
    std::fs::write(
        &path,
        format!(
            "apiVersion: wyrd/v1\nkind: Prompt\nmetadata:\n  name: cli-prompt\n  version: 1.0.0\nspec:\n  provider: openai\n  model: gpt-4o\n  messages:\n    - role: user\n      content: hello\nartifacts:\n  - relative_path: prompt.txt\n    sha256: {digest}\n    size_bytes: {}\n    content_type: text/plain\n",
            artifact.len()
        ),
    )
    .expect("prompt card writes");
    path
}

/// Writes a Service graph whose two Agents share one Prompt Card and one
/// Model, each artifact-bearing, into `temp` and returns the Service path.
///
/// # Panics
/// Panics when a file cannot be written.
fn write_multi_card_service(temp: &TempDir) -> std::path::PathBuf {
    let prompt_artifact = b"shared-prompt-artifact";
    let prompt_digest =
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(prompt_artifact));
    std::fs::write(temp.path().join("shared-prompt.txt"), prompt_artifact)
        .expect("shared prompt artifact writes");
    std::fs::write(
        temp.path().join("shared-prompt.yaml"),
        format!(
            "apiVersion: wyrd/v1\nkind: Prompt\nmetadata:\n  name: shared-prompt\n  version: 1.0.0\nspec:\n  provider: openai\n  model: gpt-4o\n  messages:\n    - role: user\n      content: hello\nartifacts:\n  - relative_path: shared-prompt.txt\n    sha256: {prompt_digest}\n    size_bytes: {}\n    content_type: text/plain\n",
            prompt_artifact.len()
        ),
    )
    .expect("shared prompt writes");

    let model_artifact = b"shared-model-artifact";
    let model_digest =
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(model_artifact));
    std::fs::write(temp.path().join("model.bin"), model_artifact).expect("model artifact writes");
    std::fs::write(
        temp.path().join("model.yaml"),
        format!(
            "apiVersion: wyrd/v1\nkind: Model\nmetadata:\n  name: shared-model\n  version: 1.0.0\nspec:\n  interface:\n    kind: Sklearn\n    meta:\n      framework_version: \"1.4.0\"\n      model_subtype: GradientBoostingClassifier\n  task_type: BinaryClassification\n  signature:\n    inputs:\n      - name: feature\n        dtype: float64\n    outputs:\n      - name: prediction\n        dtype: float64\nartifacts:\n  - relative_path: model.bin\n    sha256: {model_digest}\n    size_bytes: {}\n    content_type: application/octet-stream\n",
            model_artifact.len()
        ),
    )
    .expect("model writes");

    for (name, prompt_name) in [("agent-one", "agent-one"), ("agent-two", "agent-two")] {
        std::fs::write(
            temp.path().join(format!("{name}.yaml")),
            format!(
                "apiVersion: wyrd/v1\nkind: Agent\nmetadata:\n  name: {prompt_name}\n  version: 1.0.0\nspec:\n  prompt:\n    kind: Prompt\n    name: shared-prompt\n    version: 1.0.0\n  execution_route:\n    kind: native\n  run_config:\n    max_iterations: 2\n    timeout_ms: 1000\n"
            ),
        )
        .expect("agent writes");
    }

    let service = temp.path().join("service.yaml");
    std::fs::write(
        &service,
        "apiVersion: wyrd/v1
kind: Service
metadata:
  name: pulled-service
  version: 1.0.0
spec:
  service_type: agent
  components:
    - alias: agent-one
      ref:
        kind: Agent
        name: agent-one
        version: 1.0.0
    - alias: agent-two
      ref:
        kind: Agent
        name: agent-two
        version: 1.0.0
    - alias: model
      ref:
        kind: Model
        name: shared-model
        version: 1.0.0
    - alias: prompt
      ref:
        kind: Prompt
        name: shared-prompt
        version: 1.0.0
",
    )
    .expect("service writes");
    service
}

/// Owns the committed typed-state Card tree and its temporary test workspace.
///
/// The fixture copies stable Card documents and artifact bytes into an isolated
/// directory so public declaration and CLI declare consume the same tree a
/// maintainer can inspect under `tests/fixtures`, while each journey gets a
/// fresh bundle destination.
struct RuntimeServiceFixture {
    /// Temporary workspace containing the copied committed Card tree.
    workspace: TempDir,
    /// Directory containing the copied fixture documents and payloads.
    source_root: PathBuf,
    /// Copied Service document consumed by the CLI declare dispatcher.
    service_path: PathBuf,
    /// Destination used by the complete CLI pull command.
    bundle_dir: PathBuf,
}

impl RuntimeServiceFixture {
    /// Names of the committed documents and payloads that form this journey.
    const FILES: &[&str] = &[
        "primary.bin",
        "shadow.bin",
        "data/data.parquet",
        "triage-prompt.yaml",
        "model-primary.yaml",
        "model-shadow.yaml",
        "training.yaml",
        "agent-triage.yaml",
        "agent-inline.yaml",
        "quality.yaml",
        "model-drift.yaml",
        "typed-service.yaml",
    ];

    /// Exact alias projection expected from the committed Service graph.
    const EXPECTED_ALIASES: &[&str] = &[
        "Data-training-1.0.0",
        "Prompt-inline-prompt-0.1.0",
        "Prompt-triage-prompt-1.0.0",
        "Verifier-model-drift-1.0.0",
        "Verifier-quality-1.0.0",
        "agent_inline",
        "agent_triage",
        "model_primary",
        "model_shadow",
        "root",
        "shared_prompt",
        "triage_prompt",
    ];

    /// Create an isolated copy of the committed fixture tree.
    ///
    /// # Errors
    /// Returns an IO error when the temporary workspace cannot be created, a
    /// committed fixture cannot be read, or a fixture copy cannot be written.
    fn new() -> Result<Self, IoError> {
        let workspace = tempfile::tempdir()?;
        let source_root = workspace.path().join("source");
        let committed_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/card_lifecycle/typed_state");
        for relative in Self::FILES {
            let destination = source_root.join(relative);
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(committed_root.join(relative), &destination)?;
        }
        let service_path = source_root.join("typed-service.yaml");
        let bundle_dir = workspace.path().join("bundle");
        Ok(Self {
            workspace,
            source_root,
            service_path,
            bundle_dir,
        })
    }

    /// Return the copied path for one fixture document or artifact.
    ///
    /// # Panics
    /// Panics only when called with a relative path that is not part of the
    /// committed fixture tree; all journey call sites use [`Self::FILES`].
    fn path(&self, relative: &str) -> PathBuf {
        assert!(Self::FILES.contains(&relative));
        let path = self.source_root.join(relative);
        assert!(path.starts_with(&self.source_root));
        path
    }

    /// Return the Service document consumed by the CLI declare dispatcher.
    #[must_use]
    fn service_path(&self) -> &Path {
        &self.service_path
    }

    /// Return the complete-pull destination used by the CLI pull command.
    #[must_use]
    fn bundle_dir(&self) -> &Path {
        debug_assert!(self.bundle_dir.starts_with(self.workspace.path()));
        &self.bundle_dir
    }

    /// Declare the heavy lineage anchors through the public Cards API.
    ///
    /// Models and Data carry the three artifact payloads whose bytes the
    /// offline state later verifies. The Service declare resolves and declares
    /// every light dependency from its authored path tree.
    ///
    /// # Errors
    /// Returns the first registry or fixture-loading error encountered while
    /// declaring a dependency through [`wyrd_client::cards::Cards`].
    async fn declare_dependencies(&self, cards: &Cards) -> Result<(), WyrdError> {
        for relative in ["training.yaml", "model-primary.yaml", "model-shadow.yaml"] {
            cards.declare_from_path(&self.path(relative)).await?;
        }
        Ok(())
    }

    /// Return the exact aliases expected from the Service graph and generated
    /// canonical aliases emitted by pull.
    #[must_use]
    fn expected_aliases() -> &'static [&'static str] {
        Self::EXPECTED_ALIASES
    }
}

fn first_stderr_json(output: &Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .next()
        .expect("CLI emits a machine-readable error first");
    serde_json::from_str(line).expect("CLI error is JSON")
}

#[test]
fn declare_check_is_local_and_returns_machine_readable_card_projection() {
    let temp = tempfile::tempdir().expect("tempdir creates");
    let path = write_prompt(&temp);
    let output = run_cli(&[
        "declare",
        "--check",
        path.to_str().expect("prompt path is UTF-8"),
        "--format",
        "json",
    ]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("check output is JSON");
    assert_eq!(report["ok"], true);
    assert_eq!(report["cards"][0]["kind"], "Prompt");
    assert_eq!(report["cards"][0]["name"], "cli-prompt");
    assert!(report["cards"][0].get("source_path").is_none());
}

/// `wyrd artifact upload` publishes originals only: its help names no
/// extraction option and the removed `--extract` flag is refused before any
/// file is read or credential resolved.
///
/// # Panics
/// Panics when the help offers extraction or the removed flag still parses.
#[test]
fn artifact_upload_offers_no_extraction() {
    let help = run_cli(&["artifact", "upload", "--help"]);
    assert!(
        help.status.success(),
        "{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("--name"), "{help}");
    assert!(!help.contains("--extract"), "{help}");

    let temp = tempfile::tempdir().expect("tempdir creates");
    let source = temp.path().to_str().expect("source path is UTF-8");
    let refused = run_cli(&["artifact", "upload", source, "--name", "docs", "--extract"]);
    assert!(!refused.status.success(), "the removed flag is refused");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("--extract"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

#[test]
fn invalid_local_reference_returns_card_load_error_without_credentials() {
    let temp = tempfile::tempdir().expect("tempdir creates");
    let path = temp.path().join("missing.yaml");
    let output = run_cli(&[
        "declare",
        "--check",
        path.to_str().expect("prompt path is UTF-8"),
        "--format",
        "json",
    ]);

    assert_eq!(output.status.code(), Some(64));
    assert!(output.stdout.is_empty(), "a failed check prints no result");
    let error: Value = serde_json::from_slice(&output.stderr).expect("stderr is one document");
    assert_eq!(error["code"], "WYRD_CLI_400_CARD_LOAD");
    assert!(
        error["details"]["diagnostics"][0]["code"].is_string(),
        "{error}"
    );
}

/// Reject a peer-only Verifier listed as a Service component during local CLI planning.
#[test]
fn declare_check_rejects_verifier_service_component_with_stable_diagnostic() {
    let temp = tempfile::tempdir().expect("tempdir creates");
    let path = temp.path().join("service.yaml");
    std::fs::write(
        &path,
        "apiVersion: wyrd/v1
kind: Service
metadata:
  name: invalid-service
  version: 1.0.0
spec:
  components:
    - alias: quality
      ref:
        kind: Verifier
        name: quality
        version: 1.0.0
",
    )
    .expect("invalid Service fixture writes");

    let output = run_cli(&[
        "declare",
        "--check",
        path.to_str().expect("Service path is UTF-8"),
        "--format",
        "json",
    ]);

    assert_eq!(output.status.code(), Some(64));
    let error: Value = serde_json::from_slice(&output.stderr).expect("check error is JSON");
    assert_eq!(
        error["details"]["diagnostics"][0]["code"],
        "WYRD_SPEC_400_INVALID_SERVICE_COMPONENT_KIND"
    );
}

/// Reject an unbound Verifier in a Service-root directory during local CLI planning.
#[test]
fn declare_check_rejects_unbound_verifier_peer_with_stable_diagnostic() {
    let temp = tempfile::tempdir().expect("tempdir creates");
    std::fs::write(
        temp.path().join("service.yaml"),
        "apiVersion: wyrd/v1
kind: Service
metadata:
  name: invalid-service
  version: 1.0.0
spec: {}
",
    )
    .expect("Service fixture writes");
    std::fs::write(
        temp.path().join("quality.yaml"),
        "apiVersion: wyrd/v1
kind: Verifier
metadata:
  name: quality
  version: 1.0.0
spec:
  inputs:
    answer:
      type: json
  requirements:
    - id: answered
      statement: The agent produced an answer.
      check:
        kind: assert
        path: inputs.answer
        operator: is_not_null
",
    )
    .expect("Verifier fixture writes");

    let output = run_cli(&[
        "declare",
        "--check",
        temp.path().to_str().expect("fixture path is UTF-8"),
        "--format",
        "json",
    ]);

    assert_eq!(output.status.code(), Some(64));
    let error: Value = serde_json::from_slice(&output.stderr).expect("check error is JSON");
    assert_eq!(
        error["details"]["diagnostics"][0]["code"],
        "WYRD_SPEC_400_UNBOUND_VERIFIER_PEER"
    );
}

#[test]
fn declare_rejects_an_unreadable_artifact_manifest_before_authentication() {
    let temp = tempfile::tempdir().expect("tempdir creates");
    let path = write_prompt(&temp);
    let contents = std::fs::read_to_string(&path).expect("prompt reads");
    std::fs::write(
        &path,
        contents.replace("relative_path: prompt.txt", "relative_path: missing.txt"),
    )
    .expect("invalid prompt writes");

    let output = run_cli(&[
        "declare",
        path.to_str().expect("prompt path is UTF-8"),
        "--format",
        "json",
    ]);

    assert_eq!(output.status.code(), Some(64));
    assert_eq!(first_stderr_json(&output)["code"], "WYRD_CLI_400_CARD_LOAD");
}

/// Run the CLI with a reachable server and a bearer configured, returning
/// its output and whether the configured listener received any connection.
///
/// # Panics
/// Panics when the local listener cannot be bound or inspected.
fn run_check_against_configured_server(path: &Path) -> (Output, bool) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener binds");
    listener
        .set_nonblocking(true)
        .expect("listener becomes nonblocking");
    let server = format!(
        "http://{}",
        listener.local_addr().expect("listener has an address")
    );
    let mut command = Command::cargo_bin("wyrd").expect("wyrd binary builds");
    let empty_config =
        std::env::temp_dir().join(format!("wyrd-cli-empty-config-{}", std::process::id()));
    let output = command
        .env("WYRD_CONFIG_HOME", empty_config)
        .env("WYRD_SERVER_URL", &server)
        .env("WYRD_ACCESS_TOKEN", "configured-but-unused")
        .args([
            "declare",
            "--check",
            path.to_str().expect("Card path is UTF-8"),
            "--format",
            "json",
        ])
        .output()
        .expect("wyrd command runs");
    let contacted = match listener.accept() {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(error) => panic!("listener accept failed: {error}"),
    };
    (output, contacted)
}

/// `declare --check` validates the referenced disk files without contacting
/// a configured server: valid input returns the candidates, while a missing
/// transitive Card file and a missing artifact source fail with located
/// loader diagnostics.
///
/// # Panics
/// Panics when the check contacts the server or reports the wrong outcome.
#[test]
fn declare_check_validates_disk_references_without_contacting_a_configured_server() {
    let temp = tempfile::tempdir().expect("tempdir creates");
    let prompt = write_prompt(&temp);
    let (valid, contacted) = run_check_against_configured_server(&prompt);
    assert!(
        valid.status.success(),
        "{}",
        String::from_utf8_lossy(&valid.stderr)
    );
    assert!(!contacted, "a valid check contacted the configured server");
    let report: Value = serde_json::from_slice(&valid.stdout).expect("check output is JSON");
    assert_eq!(report["ok"], true);
    assert_eq!(report["cards"][0]["name"], "cli-prompt");

    let service = temp.path().join("service.yaml");
    std::fs::write(
        &service,
        "apiVersion: wyrd/v1
kind: Service
metadata:
  name: missing-component
  version: 1.0.0
spec:
  components:
    - alias: agent
      ref: ./missing-agent.yaml
",
    )
    .expect("Service fixture writes");
    let missing_artifact = temp.path().join("missing-artifact");
    std::fs::create_dir(&missing_artifact).expect("artifact case directory creates");
    let contents = std::fs::read_to_string(&prompt).expect("prompt reads");
    let broken_prompt = missing_artifact.join("prompt.yaml");
    std::fs::write(
        &broken_prompt,
        contents.replace("relative_path: prompt.txt", "relative_path: missing.txt"),
    )
    .expect("missing-artifact prompt writes");

    for invalid in [&service, &broken_prompt] {
        let (output, contacted) = run_check_against_configured_server(invalid);
        assert!(
            !contacted,
            "an invalid check contacted the configured server"
        );
        assert_eq!(output.status.code(), Some(64), "{}", invalid.display());
        assert!(output.stdout.is_empty(), "a failed check prints no result");
        let error: Value =
            serde_json::from_slice(&output.stderr).expect("stderr is one error document");
        assert_eq!(error["code"], "WYRD_CLI_400_CARD_LOAD");
        let diagnostic = &error["details"]["diagnostics"][0];
        assert!(
            diagnostic["code"]
                .as_str()
                .is_some_and(|code| code.starts_with("WYRD_")),
            "{error}"
        );
        assert!(diagnostic["path"].as_str().is_some(), "{error}");
    }
}

/// The removed `plan`, `apply`, and `load` verbs are usage errors, not aliases.
///
/// Each verb is invoked with `--help`, the one argument an alias would accept
/// without contacting a server, so a surviving alias would exit 0 with its
/// help instead of the parser's usage code.
///
/// # Panics
/// Panics when the `wyrd` binary cannot run or any removed verb exits with a
/// code other than 64.
#[test]
fn removed_card_verbs_are_usage_errors() {
    for verb in ["plan", "apply", "load"] {
        let output = run_cli(&[verb, "--help"]);
        assert_eq!(output.status.code(), Some(64), "{verb} is still accepted");
    }
}

#[test]
fn delete_rejects_ambiguous_named_selector_before_client_construction() {
    let output = run_cli(&[
        "delete",
        "--kind",
        "Prompt",
        "--name",
        "cli-prompt",
        "--format",
        "json",
    ]);

    assert_eq!(output.status.code(), Some(64));
    assert_eq!(
        first_stderr_json(&output)["code"],
        "WYRD_CLI_400_DELETE_SELECTOR_EXACT"
    );
}

/// `pull` without `--output-dir` is refused by the parser before any client,
/// credential, or server is consulted, and the refusal names the missing
/// destination so a caller learns where the bundle must go.
///
/// # Panics
/// Panics when the `wyrd` binary cannot run, the exit code is not 64, or
/// stderr does not name `--output-dir`.
#[test]
fn pull_requires_an_output_directory_before_client_construction() {
    let output = run_cli(&[
        "pull",
        "--kind",
        "Prompt",
        "--name",
        "cli-prompt",
        "--format",
        "json",
    ]);

    assert_eq!(output.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--output-dir"));
}

/// Keep `pull` help successful, bundle-specific, and free of argv credentials.
#[test]
fn pull_help_describes_the_bundle_and_does_not_advertise_argv_credentials() {
    let output = run_cli(&["pull", "--help"]);
    let help = String::from_utf8_lossy(&output.stdout);

    assert_eq!(output.status.code(), Some(0));
    assert!(help.contains("reachable graph"));
    assert!(help.contains("--output-dir"));
    assert!(help.contains("complete artifact downloads"));
    assert!(help.contains("--metadata-only"));
    assert!(help.contains("not runnable"));
    assert!(!help.contains("--token"));
}

/// `get` reads one envelope: it takes no output directory or bundle mode.
///
/// Its help names the envelope and advertises neither bundle option, and a
/// `get` given `--output-dir` is refused by the parser instead of writing a
/// bundle, so the envelope read and the bundle pull stay separate commands.
///
/// # Panics
/// Panics when the `wyrd` binary cannot run, help exits non-zero or mentions
/// a bundle option, or `get --output-dir` exits with a code other than 64.
#[test]
fn get_help_describes_one_envelope_without_bundle_options() {
    let output = run_cli(&["get", "--help"]);
    let help = String::from_utf8_lossy(&output.stdout);

    assert_eq!(output.status.code(), Some(0));
    assert!(help.contains("envelope"));
    assert!(!help.contains("--output-dir"));
    assert!(!help.contains("--metadata-only"));
    let refused = run_cli(&[
        "get",
        "--kind",
        "Prompt",
        "--name",
        "cli-prompt",
        "--output-dir",
        "bundle",
    ]);
    assert_eq!(refused.status.code(), Some(64));
}

#[test]
fn card_help_rejects_removed_token_argument() {
    let output = run_cli(&["list", "--token", "secret-value"]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(64));
    assert!(stderr.contains("unexpected argument '--token'"));
    assert!(!stderr.contains("secret-value"));
}

#[test]
fn card_rejects_remote_cleartext_before_resolving_credentials() {
    let output = run_cli(&["list", "--server", "http://example.com", "--format", "json"]);

    assert!(!output.status.success());
    let error = first_stderr_json(&output);
    assert_eq!(error["code"], "WYRD_CLI_400_CLIENT_CONFIG");
    assert!(
        error["message"]
            .as_str()
            .expect("configuration detail is a string")
            .contains("remote cleartext HTTP is not allowed")
    );
}

#[test]
fn card_reports_the_credential_chain_when_no_credential_is_available() {
    let output = run_cli(&[
        "list",
        "--server",
        "https://example.com",
        "--format",
        "json",
    ]);

    assert!(!output.status.success());
    let error = first_stderr_json(&output);
    assert_eq!(error["code"], "WYRD_CLI_401_NO_CREDENTIALS");
    assert!(
        error["remediation"]
            .as_str()
            .expect("credential remediation is a string")
            .contains("WYRD_ACCESS_TOKEN")
    );
}

#[cfg(test)]
mod pg_tests {
    use super::*;
    use secrecy::SecretString;
    use std::sync::Arc;
    use tokio::task::JoinHandle;
    use wyrd_client::WyrdClient;
    use wyrd_client::auth::AuthMiddleware;
    use wyrd_client::cards::CardSelector;
    use wyrd_client::config::ClientConfig;
    use wyrd_client::transport::{HttpTransport, ResolvedCredential};
    use wyrd_server_registry::storage::inventory::{ObjectOrigin, ObjectState};
    use wyrd_testing::Bootstrap;
    use wyrd_testing::principal::within_propagation;

    async fn start_cli_server() -> (
        WyrdTestServer,
        String,
        TempDir,
        CancellationToken,
        JoinHandle<()>,
    ) {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").expect("CLI test listener binds");
        socket
            .set_nonblocking(true)
            .expect("CLI test listener becomes nonblocking");
        let address = socket
            .local_addr()
            .expect("CLI test listener has an address");
        let base_url = format!("http://{address}");
        let storage_root = tempfile::tempdir().expect("CLI storage root creates");
        let server = WyrdTestServer::builder()
            .with_storage_settings(StorageSettings {
                backend: BackendConfig::Local {
                    root: storage_root.path().to_path_buf(),
                },
                require_encryption: false,
                presign_ttl: std::time::Duration::from_mins(10),
                part_size_bytes: 16 * 1024 * 1024,
                multipart_threshold_bytes: 100 * 1024 * 1024,
            })
            .start_in_process()
            .await
            .expect("CLI test server starts");
        let router = wyrd_server::build_router(server.state().clone());
        let listener =
            tokio::net::TcpListener::from_std(socket).expect("CLI test listener converts to Tokio");
        let shutdown = CancellationToken::new();
        let serve_shutdown = shutdown.clone();
        let serve_handle = tokio::spawn(async move {
            let _ = wyrd_server::app::serve::serve(router, listener, serve_shutdown).await;
        });
        (server, base_url, storage_root, shutdown, serve_handle)
    }

    async fn stop_cli_server(
        server: WyrdTestServer,
        shutdown: CancellationToken,
        serve_handle: JoinHandle<()>,
    ) {
        shutdown.cancel();
        serve_handle.await.expect("CLI test server joins");
        server.shutdown().await.expect("test server shuts down");
    }

    /// Poll a Drift Verifier's served Card status until its baseline is fitted.
    ///
    /// Proves the fixture baseline Data carries a genuine, fittable Parquet
    /// artifact: the server's fitter reads it from storage and settles the
    /// baseline `ready`.
    ///
    /// # Panics
    /// Panics when the Verifier cannot be read, serves no baseline status,
    /// the fit fails, or the baseline is not ready within 90 seconds.
    async fn wait_baseline_ready(cards: &Cards, verifier: serde_json::Value) {
        let verifier: CardRef = serde_json::from_value(verifier).expect("verifier CardRef parses");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
        loop {
            let baseline = cards
                .get(CardSelector::exact(verifier.clone()))
                .await
                .expect("drift verifier reads")
                .status
                .and_then(|status| status.verification)
                .and_then(|verification| verification.baseline)
                .expect("a PSI Verifier serves baseline status");
            match baseline.state.as_str() {
                "ready" => return,
                "failed" => panic!("{} baseline failed to fit: {baseline:?}", verifier.name),
                _ => {}
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{} baseline never fitted: {baseline:?}",
                verifier.name
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// Build the public registry handle used by the CLI journey's dependency
    /// declaration calls.
    ///
    /// The handle exercises the same authenticated HTTP client boundary as a
    /// caller; it does not access the registry engine or database directly.
    ///
    /// # Panics
    /// Panics when the authenticated transport cannot be assembled from the
    /// test server URL and bootstrapped bearer token.
    async fn public_cards_client(base_url: &str, jwt: &str) -> Cards {
        let mut config = ClientConfig::default();
        config.http.base_url = base_url.to_owned();
        let auth = AuthMiddleware::new(
            &config,
            ResolvedCredential::BearerToken(SecretString::from(jwt.to_owned())),
        )
        .expect("registry auth middleware builds");
        let transport = HttpTransport::new(&config.http, Arc::clone(&auth))
            .expect("registry HTTP transport builds");
        Cards::connect_with(&WyrdClient::from_parts(auth, transport, config.grpc))
            .await
            .expect("handle connects")
    }

    /// Run one CLI dispatcher invocation and decode its successful JSON body.
    ///
    /// # Errors
    /// Returns a string error when the subprocess exits unsuccessfully or its
    /// stdout is not a JSON value.
    /// Run `arguments` as `token` with `RUST_LOG=debug` and `config_home` as
    /// the Wyrd configuration directory, so requested tracing has a known
    /// diagnostic log.
    ///
    /// # Panics
    /// Panics when the subprocess cannot start or its blocking task fails.
    async fn run_cli_logged(arguments: Vec<String>, token: &str, config_home: &Path) -> Output {
        let token = token.to_owned();
        let config_home = config_home.to_path_buf();
        tokio::task::spawn_blocking(move || {
            cli_command(Some(&token))
                .env("WYRD_CONFIG_HOME", config_home)
                .env("RUST_LOG", "debug")
                .args(arguments)
                .output()
                .expect("wyrd command runs")
        })
        .await
        .expect("CLI subprocess joins")
    }

    async fn run_cli_json(arguments: Vec<String>, token: &str) -> Result<Value, String> {
        let output = run_cli_owned_with_token(arguments, Some(token.to_owned())).await;
        if !output.status.success() {
            return Err(format!(
                "CLI exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("CLI stdout is not JSON: {error}"))
    }

    /// Decode the exact Service root reference from an declare receipt.
    ///
    /// # Errors
    /// Returns a JSON decoding error when the receipt has no valid `root`
    /// CardRef object.
    fn exact_root_ref(receipt: &Value) -> Result<CardRef, JsonError> {
        serde_json::from_value(receipt["root"].clone())
    }

    /// Build the exact UID-based CLI get command for a Service root.
    ///
    /// # Errors
    /// Returns an error when the root lacks its required UID or the output
    /// directory cannot be represented as UTF-8 for command-line transport.
    fn exact_get_args(root: &CardRef, bundle: &Path, server: &str) -> Result<Vec<String>, String> {
        let uid = root
            .uid
            .as_ref()
            .ok_or_else(|| "Service root receipt has no UID".to_owned())?;
        let bundle = bundle
            .to_str()
            .ok_or_else(|| "bundle path is not UTF-8".to_owned())?;
        Ok(vec![
            "pull".to_owned(),
            "--kind".to_owned(),
            root.kind.wire_name().to_owned(),
            "--uid".to_owned(),
            uid.to_string(),
            "--output-dir".to_owned(),
            bundle.to_owned(),
            "--server".to_owned(),
            server.to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ])
    }

    /// Assert that every pulled model and data artifact has the expected
    /// bytes, digest, and verified local path.
    ///
    /// The assertions prove artifact payloads remain external to typed holder
    /// values while the `WyrdState` artifact index still exposes verified files.
    ///
    /// # Panics
    /// Panics when an expected artifact is absent, unreadable, or differs from
    /// its committed fixture bytes or digest.
    fn assert_verified_artifact_bytes(state: &WyrdState) {
        for (alias, expected) in [
            ("model_primary", b"primary-model\n".as_slice()),
            ("model_shadow", b"shadow-model\n".as_slice()),
            (
                "Data-training-1.0.0",
                include_bytes!("fixtures/card_lifecycle/typed_state/data/data.parquet").as_slice(),
            ),
        ] {
            let (dir, inventory) = published_artifacts(state, alias);
            assert_eq!(inventory.len(), 1, "{alias} has one fixture artifact");
            let artifact = &inventory[0];
            let payload = dir.join(&artifact.relative_path);
            assert_eq!(
                std::fs::read(&payload).expect("artifact bytes read"),
                expected
            );
            assert_eq!(
                usize::try_from(artifact.size_bytes).expect("manifest size is non-negative"),
                expected.len()
            );
            let expected_digest =
                base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(expected));
            assert_eq!(artifact.sha256, expected_digest);
            assert!(payload.is_file());
        }
    }

    /// The verified payload directory `state` loaded for `alias`, and the
    /// artifact inventory the pull published beside it.
    ///
    /// # Panics
    /// Panics when the alias has no payload directory or the inventory is
    /// unreadable.
    fn published_artifacts(
        state: &WyrdState,
        alias: &str,
    ) -> (PathBuf, Vec<wyrd_spec::registry::BundleArtifactManifest>) {
        let dir = state
            .artifact_dir(alias)
            .expect("alias resolves")
            .expect("alias has payloads")
            .to_path_buf();
        let inventory = std::fs::read_to_string(
            dir.parent()
                .expect("payload directory has a Card directory")
                .join("artifacts.yaml"),
        )
        .expect("inventory reads");
        (
            dir,
            serde_yaml::from_str(&inventory).expect("inventory parses"),
        )
    }

    /// Assert exact version and UID identity for every Card represented by an
    /// alias in the pulled graph.
    ///
    /// # Panics
    /// Panics when an alias is unresolved, a CardRef is not versioned, a UID is
    /// absent or empty, or aliases do not cover ten unique Cards.
    fn assert_all_refs_are_uid_pinned(state: &WyrdState) {
        let aliases = state.aliases().collect::<Vec<_>>();
        let mut refs = BTreeSet::new();
        for alias in aliases {
            let card_ref = state.card_ref(alias).expect("alias CardRef resolves");
            assert!(card_ref.version.as_str().contains('.'));
            let uid = card_ref.uid.as_ref().expect("CardRef has UID");
            assert!(!uid.to_string().is_empty());
            refs.insert(card_ref.to_string());
        }
        assert_eq!(refs.len(), 10);
    }

    /// Assert no loaded Card retains an authored or unresolved path reference.
    ///
    /// # Panics
    /// Panics when an alias or Card cannot be loaded or any unique envelope
    /// still contains an unresolved reference path.
    fn assert_no_unresolved_paths(state: &WyrdState) {
        let aliases = state.aliases().collect::<Vec<_>>();
        let mut refs = BTreeSet::new();
        for alias in aliases {
            let card_ref = state.card_ref(alias).expect("alias CardRef resolves");
            if refs.insert(card_ref.to_string()) {
                let card = state.card(alias).expect("Card envelope resolves");
                assert!(
                    unresolved_card_ref_paths(&card.spec).is_empty(),
                    "{card_ref} contains unresolved paths"
                );
            }
        }
    }

    /// An Artifact file declared through the CLI still completes through the
    /// shared upload lifecycle beside verification Files: it pulls back with
    /// its exact bytes, and its Card-file record never stands in for a
    /// verification File of identical content.
    ///
    /// # Panics
    /// Panics when the server fails to start, a CLI command fails, the pulled
    /// bytes differ, or the evidence plan reuses the Card file.
    #[tokio::test]
    async fn artifact_upload_keeps_shared_completion() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let path = write_prompt(&temp);
        let (server, base_url, _storage_root, shutdown, serve_handle) = start_cli_server().await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-artifact-writer", &["editor"])
            .await
            .expect("writer bootstraps")
        else {
            panic!("writer bootstrap returned a non-user principal");
        };
        let receipt = run_cli_json(
            vec![
                "declare".to_owned(),
                path.to_str().expect("prompt path is UTF-8").to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            &jwt,
        )
        .await
        .expect("the Prompt declares");
        let uid = receipt["root"]["uid"]
            .as_str()
            .expect("receipt names a UID");
        let pulled = temp.path().join("pulled");
        run_cli_json(
            vec![
                "pull".to_owned(),
                "--kind".to_owned(),
                "Prompt".to_owned(),
                "--uid".to_owned(),
                uid.to_owned(),
                "--output-dir".to_owned(),
                pulled.to_str().expect("pull path is UTF-8").to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            &jwt,
        )
        .await
        .expect("the Prompt pulls");
        assert_eq!(
            std::fs::read(pulled.join("cards/root/artifacts/prompt.txt"))
                .expect("pulled artifact reads"),
            b"cli-card-artifact"
        );

        let artifact = b"cli-card-artifact";
        let planned: Value = reqwest::Client::new()
            .post(format!(
                "{base_url}/v1/tenants/test-tenant-1/verification/evidence"
            ))
            .header("x-wyrd-access-token", format!("Bearer {jwt}"))
            .json(&serde_json::json!({ "files": [{
                "sha256": format!("{:x}", sha2::Sha256::digest(artifact)),
                "size_bytes": artifact.len(),
            }] }))
            .send()
            .await
            .expect("the server answers")
            .error_for_status()
            .expect("the plan is admitted")
            .json()
            .await
            .expect("the plan decodes");
        assert_eq!(
            planned["uploads"].as_array().map(Vec::len),
            Some(1),
            "a Card file never supplies a verification File: {planned}"
        );
        stop_cli_server(server, shutdown, serve_handle).await;
    }

    #[tokio::test]
    async fn card_lifecycle_cli_journey() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let path = write_prompt(&temp);
        let (server, base_url, storage_root, shutdown, serve_handle) = start_cli_server().await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-lifecycle-writer", &["editor"])
            .await
            .expect("writer bootstraps")
        else {
            panic!("writer bootstrap returned a non-user principal");
        };
        let Bootstrap::User {
            jwt: denied_jwt, ..
        } = server
            .bootstrap_user("cli-lifecycle-denied", &[])
            .await
            .expect("denied user bootstraps")
        else {
            panic!("denied bootstrap returned a non-user principal");
        };

        let path_string = path.to_str().expect("prompt path is UTF-8");
        let declare_arguments = vec![
            "declare".to_owned(),
            path_string.to_owned(),
            "--server".to_owned(),
            base_url.clone(),
            "--format".to_owned(),
            "json".to_owned(),
        ];
        let plan = run_cli_async!("declare", "--check", path_string, "--format", "json");
        assert!(
            plan.status.success(),
            "{}",
            String::from_utf8_lossy(&plan.stderr)
        );

        let denied = run_cli_async_with_token!(
            &denied_jwt,
            "declare",
            path_string,
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert_eq!(denied.status.code(), Some(77));
        assert_eq!(first_stderr_json(&denied)["status"], 403);

        let declared = run_cli_owned_with_token(declare_arguments, Some(jwt.clone())).await;
        assert!(
            declared.status.success(),
            "{}",
            String::from_utf8_lossy(&declared.stderr)
        );
        let receipt: Value = serde_json::from_slice(&declared.stdout).expect("receipt is JSON");
        assert_eq!(receipt["outcomes"][0]["outcome"], "declared");
        let uid = receipt["root"]["uid"]
            .as_str()
            .expect("receipt contains a root UID")
            .to_owned();

        let replay = run_cli_async_with_token!(
            &jwt,
            "declare",
            path_string,
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            replay.status.success(),
            "{}",
            String::from_utf8_lossy(&replay.stderr)
        );
        let replay_receipt: Value =
            serde_json::from_slice(&replay.stdout).expect("replay receipt is JSON");
        assert_eq!(replay_receipt["root"]["uid"], uid);

        let denied_get = run_cli_async_with_token!(
            &denied_jwt,
            "pull",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--output-dir",
            temp.path()
                .join("denied-pull")
                .to_str()
                .expect("denied pull path is UTF-8"),
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert_eq!(denied_get.status.code(), Some(77));
        let denied_error = first_stderr_json(&denied_get);
        assert_eq!(denied_error["kind"], "wyrd_cli_error");
        assert_eq!(denied_error["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
        assert_eq!(denied_error["status"], 403);
        assert_eq!(
            denied_error["remediation"],
            "Request the required role from a workspace admin."
        );
        assert!(!temp.path().join("denied-pull").exists());

        let get = run_cli_async_with_token!(
            &jwt,
            "pull",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--output-dir",
            temp.path()
                .join("pulled")
                .to_str()
                .expect("pull path is UTF-8"),
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            get.status.success(),
            "{}",
            String::from_utf8_lossy(&get.stderr)
        );
        let pulled: Value = serde_json::from_slice(&get.stdout).expect("get output is JSON");
        assert_eq!(pulled["root"]["uid"], uid);
        assert_eq!(pulled["mode"], "complete");
        assert_eq!(pulled["card_count"], 1);
        assert!(
            !std::fs::read(temp.path().join("pulled/metadata.yaml"))
                .expect("pulled metadata reads")
                .is_empty()
        );
        assert_eq!(
            std::fs::read(temp.path().join("pulled/cards/root/artifacts/prompt.txt"))
                .expect("pulled artifact reads"),
            b"cli-card-artifact"
        );

        let metadata_only = run_cli_async_with_token!(
            &jwt,
            "pull",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--output-dir",
            temp.path()
                .join("metadata-only")
                .to_str()
                .expect("metadata path is UTF-8"),
            "--metadata-only",
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            metadata_only.status.success(),
            "{}",
            String::from_utf8_lossy(&metadata_only.stderr)
        );
        let metadata: Value =
            serde_json::from_slice(&metadata_only.stdout).expect("metadata output is JSON");
        assert_eq!(metadata["mode"], "metadata");
        assert!(
            !temp
                .path()
                .join("metadata-only/cards/root/artifacts/prompt.txt")
                .exists()
        );

        let rerun = run_cli_async_with_token!(
            &jwt,
            "pull",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--output-dir",
            temp.path()
                .join("metadata-only")
                .to_str()
                .expect("rerun path is UTF-8"),
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            rerun.status.success(),
            "{}",
            String::from_utf8_lossy(&rerun.stderr)
        );
        let rerun_summary: Value = serde_json::from_slice(&rerun.stdout).expect("rerun JSON");
        assert_eq!(rerun_summary["mode"], "complete");
        assert_eq!(
            std::fs::read(
                temp.path()
                    .join("metadata-only/cards/root/artifacts/prompt.txt")
            )
            .expect("rerun artifact reads"),
            b"cli-card-artifact"
        );

        let list = run_cli_async_with_token!(
            &jwt,
            "list",
            "--kind",
            "Prompt",
            "--name",
            "cli-prompt",
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            list.status.success(),
            "{}",
            String::from_utf8_lossy(&list.stderr)
        );
        let listed: Value = serde_json::from_slice(&list.stdout).expect("list output is JSON");
        assert_eq!(listed["items"].as_array().expect("list items").len(), 1);

        let latest = run_cli_async_with_token!(
            &jwt,
            "latest",
            "--kind",
            "Prompt",
            "--name",
            "cli-prompt",
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            latest.status.success(),
            "{}",
            String::from_utf8_lossy(&latest.stderr)
        );
        let resolved: Value =
            serde_json::from_slice(&latest.stdout).expect("latest output is JSON");
        assert_eq!(resolved["card_ref"]["uid"], uid);

        let latest_dir = temp.path().join("latest-pulled");
        let latest_get = run_cli_async_with_token!(
            &jwt,
            "pull",
            "--kind",
            "Prompt",
            "--name",
            "cli-prompt",
            "--output-dir",
            latest_dir.to_str().expect("latest path is UTF-8"),
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            latest_get.status.success(),
            "{}",
            String::from_utf8_lossy(&latest_get.stderr)
        );
        let latest_summary: Value =
            serde_json::from_slice(&latest_get.stdout).expect("latest pull JSON");
        assert_eq!(latest_summary["root"]["uid"], uid);
        let latest_manifest: Value = serde_yaml::from_reader(
            std::fs::File::open(latest_dir.join("metadata.yaml")).expect("latest manifest opens"),
        )
        .expect("latest manifest reads");
        assert_eq!(latest_manifest["root"]["version"], "1.0.0");

        let get_cwd = temp.path().join("get-cwd");
        std::fs::create_dir(&get_cwd).expect("get working directory creates");
        let envelope = tokio::task::spawn_blocking({
            let get_cwd = get_cwd.clone();
            let arguments = [
                "get", "--kind", "Prompt", "--uid", &uid, "--server", &base_url, "--format", "json",
            ]
            .map(str::to_owned);
            let jwt = jwt.clone();
            move || {
                Command::cargo_bin("wyrd")
                    .expect("wyrd binary builds")
                    .current_dir(get_cwd)
                    .env("WYRD_ACCESS_TOKEN", jwt)
                    .env_remove("WYRD_WORKLOAD_TOKEN")
                    .env_remove("WYRD_TENANT")
                    .env_remove("WYRD_API_KEY")
                    .args(arguments)
                    .output()
                    .expect("wyrd command runs")
            }
        })
        .await
        .expect("CLI subprocess joins");
        assert!(
            envelope.status.success(),
            "{}",
            String::from_utf8_lossy(&envelope.stderr)
        );
        let card: Value = serde_json::from_slice(&envelope.stdout).expect("get output is JSON");
        assert_eq!(card["apiVersion"], "wyrd/v1");
        assert_eq!(card["kind"], "Prompt");
        assert_eq!(card["metadata"]["uid"], uid);
        assert_eq!(card["metadata"]["name"], "cli-prompt");
        assert!(
            std::fs::read_dir(&get_cwd)
                .expect("get working directory lists")
                .next()
                .is_none(),
            "get wrote local files"
        );

        let superuser = server
            .pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens");
        let original_storage_path: String = sqlx::query_scalar(
            "SELECT storage_path FROM wyrd.storage_multipart_uploads \
              WHERE card_uid = $1 AND status = 'completed'",
        )
        .bind(&uid)
        .fetch_one(&superuser)
        .await
        .expect("artifact storage path reads");
        // Corrupt the stored bytes, not the inventory row: the server refuses a
        // row that disagrees with the committed Card's artifact hash before any
        // download, so only tampered bytes reach client-side verification.
        let artifact_path = storage_root
            .path()
            .join(original_storage_path.trim_start_matches("wyrd://"));
        std::fs::write(&artifact_path, b"cli-card-XXXXXXXX")
            .expect("artifact bytes corrupt with the same length");
        let digest_mismatch = run_cli_async_with_token!(
            &jwt,
            "pull",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--output-dir",
            temp.path()
                .join("digest-mismatch")
                .to_str()
                .expect("digest mismatch path is UTF-8"),
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(!digest_mismatch.status.success());
        assert_eq!(
            first_stderr_json(&digest_mismatch)["code"],
            "WYRD_REGISTRY_507_ARTIFACT_VERIFY_FAILED",
            "{}",
            String::from_utf8_lossy(&digest_mismatch.stderr)
        );
        assert!(!temp.path().join("digest-mismatch").exists());

        std::fs::write(&artifact_path, b"cli-card-artifact-with-extra-bytes")
            .expect("artifact bytes corrupt with a different length");
        let size_mismatch = run_cli_async_with_token!(
            &jwt,
            "pull",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--output-dir",
            temp.path()
                .join("size-mismatch")
                .to_str()
                .expect("size mismatch path is UTF-8"),
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(!size_mismatch.status.success());
        assert_eq!(
            first_stderr_json(&size_mismatch)["code"],
            "WYRD_REGISTRY_507_ARTIFACT_VERIFY_FAILED"
        );
        assert!(!temp.path().join("size-mismatch").exists());
        std::fs::write(&artifact_path, b"cli-card-artifact").expect("artifact bytes restore");

        // Record a completed inventory object whose path escapes its Card; a
        // read refuses it rather than serving a path outside the Card.
        let (acked_tx, acked_rx) = tokio::sync::oneshot::channel();
        let recorded_at = chrono::Utc::now();
        let fact = wyrd_spec::storage::ObjectFact {
            storage_path: original_storage_path
                .trim_start_matches("wyrd://")
                .to_owned(),
            backend: server.state().storage.backend(),
            size_bytes: 17,
            origin: ObjectOrigin::CardFile,
            card_uid: Some(uid.parse().expect("the Card uid parses")),
            relative_path: Some("../escape".to_owned()),
            state: ObjectState::Completed,
            recorded_at,
            recorder_id: uuid::Uuid::now_v7(),
            began_at: recorded_at,
            detail: wyrd_spec::storage::ObjectDetail {
                sha256: Some(
                    base64::engine::general_purpose::STANDARD
                        .encode(sha2::Sha256::digest(b"cli-card-artifact")),
                ),
                ..wyrd_spec::storage::ObjectDetail::default()
            },
        };
        server.state().bifrost.scribe_outbox().stage(
            server.data_tenant_id(),
            wyrd_server_outbox::scribe_outbox::ScribeWrite::from(
                wyrd_runtime::objects::StagedObject {
                    fact,
                    acked: acked_tx,
                },
            ),
        );
        acked_rx.await.expect("the escaping object records");
        let unsafe_path = run_cli_async_with_token!(
            &jwt,
            "pull",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--output-dir",
            temp.path()
                .join("unsafe-path")
                .to_str()
                .expect("unsafe path is UTF-8"),
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(!unsafe_path.status.success());
        assert_eq!(
            first_stderr_json(&unsafe_path)["code"],
            "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
        );
        assert!(!temp.path().join("unsafe-path").exists());

        let deleted = run_cli_async_with_token!(
            &jwt, "delete", "--kind", "Prompt", "--uid", &uid, "--server", &base_url, "--format",
            "json",
        );
        assert!(
            deleted.status.success(),
            "{}",
            String::from_utf8_lossy(&deleted.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&deleted.stdout).expect("delete output is JSON")["deleted"],
            true
        );

        stop_cli_server(server, shutdown, serve_handle).await;
    }

    /// Prove the public CLI declare/get path publishes a complete bundle that
    /// remains usable through native typed WyrdState after server shutdown.
    ///
    /// The journey exercises public declaration, CLI subprocesses, complete
    /// artifact pull, exact alias projection, and offline typed access
    /// after the originating server and connection endpoint are gone.
    ///
    /// # Panics
    /// Panics when fixture creation, public declaration, CLI declare/get,
    /// server shutdown, offline loading, or any typed-state invariant fails.
    ///
    /// # Cancellation
    /// Cancellation may leave temporary fixture files or an embedded test
    /// server awaiting cleanup; the published bundle is written atomically and
    /// offline loading does not leave partial in-memory state.
    #[tokio::test]
    async fn cli_bundle_loads_typed_wyrdstate_after_server_shutdown() {
        let fixture = RuntimeServiceFixture::new().expect("typed fixture copies");
        let server = WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .start_bound()
            .await
            .expect("bound WyrdTestServer starts");
        let base_url = server
            .base_url()
            .expect("bound server exposes base URL")
            .to_owned();
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("typed-state-journey", &["editor"])
            .await
            .expect("journey writer bootstraps")
        else {
            panic!("journey bootstrap returned a non-user principal");
        };

        let cards = public_cards_client(&base_url, &jwt).await;
        fixture
            .declare_dependencies(&cards)
            .await
            .expect("journey dependencies declare through public Cards API");
        let declare = run_cli_json(
            vec![
                "declare".to_owned(),
                fixture
                    .service_path()
                    .to_str()
                    .expect("service path is UTF-8")
                    .to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            &jwt,
        )
        .await;
        let receipt = declare.expect("CLI declare succeeds");
        wait_baseline_ready(
            &cards,
            json!({"kind": "Verifier", "name": "model-drift", "version": "1.0.0"}),
        )
        .await;
        let service_ref = exact_root_ref(&receipt).expect("declare root is an exact CardRef");
        assert_eq!(service_ref.kind, wyrd_spec::envelope::CardKind::Service);
        assert_eq!(service_ref.name.as_str(), "typed-service");
        assert_eq!(service_ref.version.as_str(), "1.0.0");
        assert!(service_ref.uid.is_some());

        let summary = run_cli_json(
            exact_get_args(&service_ref, fixture.bundle_dir(), &base_url)
                .expect("exact get arguments build"),
            &jwt,
        )
        .await
        .expect("CLI get succeeds");
        assert_eq!(summary["mode"], "complete");
        assert_eq!(summary["card_count"], 10);
        assert_eq!(summary["downloaded_artifact_count"], 3);

        drop(cards);
        server.shutdown().await.expect("bound server shuts down");

        let state =
            WyrdState::from_path(fixture.bundle_dir()).expect("complete bundle loads offline");
        assert_eq!(state.root_ref(), &service_ref);
        assert_eq!(state.service().metadata.name.as_str(), "typed-service");
        assert_eq!(
            state
                .model("model_primary")
                .expect("primary model resolves")
                .name,
            "primary"
        );
        assert_eq!(
            state
                .model("model_shadow")
                .expect("shadow model resolves")
                .name,
            "shadow"
        );
        assert_eq!(
            state
                .data("Data-training-1.0.0")
                .expect("data resolves")
                .name,
            "training"
        );
        assert_eq!(
            state
                .agent("agent_triage")
                .expect("shared agent resolves")
                .card()
                .name,
            "triage"
        );
        assert_eq!(
            state
                .agent("agent_inline")
                .expect("inline agent resolves")
                .card()
                .name,
            "inline"
        );
        assert_eq!(
            state.prompt("triage_prompt").expect("prompt resolves").name,
            "triage-prompt"
        );
        assert!(std::ptr::eq(
            state
                .agent("agent_triage")
                .expect("shared agent resolves")
                .prompt(),
            state.prompt("triage_prompt").expect("prompt resolves")
        ));
        let inline_card = state
            .agent("agent_inline")
            .expect("inline agent resolves")
            .prompt();
        assert_eq!(inline_card.name, "inline-prompt");
        let inline_prompt = &inline_card.metadata.prompt;
        assert_eq!(inline_prompt.model, "gpt-4o");
        assert!(
            serde_json::to_string(&inline_prompt.request)
                .expect("inline prompt serializes")
                .contains("Inline triage")
        );
        assert_eq!(
            state
                .verifier("Verifier-quality-1.0.0")
                .expect("assert verifier resolves")
                .requirements
                .len(),
            1
        );
        let drift = state
            .verifier("Verifier-model-drift-1.0.0")
            .expect("drift verifier resolves");
        assert_eq!(drift.description.as_deref(), Some("fixture drift"));
        assert!(matches!(
            drift.requirements.as_slice(),
            [requirement] if matches!(requirement.check, Check::Drift(_))
        ));
        assert_verified_artifact_bytes(&state);
        assert_all_refs_are_uid_pinned(&state);
        assert_no_unresolved_paths(&state);
        let aliases = state.aliases().collect::<Vec<_>>();
        assert_eq!(aliases, RuntimeServiceFixture::expected_aliases());
    }

    /// Exercise the canonical authored-directory fixture through real CLI and server boundaries.
    ///
    /// The journey first checks the complete directory, declares the external
    /// Data and Model prerequisites exactly as separate user workflows would,
    /// applies every canonical submission, and pulls the reachable
    /// Service graph through CLI `get`.
    ///
    /// # Panics
    /// Panics when the committed fixture drifts, any CLI operation fails, the
    /// server returns an incomplete receipt, or complete pull omits an
    /// observability peer.
    ///
    /// # Cancellation
    /// Cancellation may leave the in-process server awaiting harness cleanup;
    /// all declared state belongs to the journey's isolated tenant.
    #[tokio::test]
    async fn canonical_authored_directory_runs_real_cli_journey() {
        let fixture_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/loader/end_to_end");
        let prerequisites = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/loader/end_to_end_prerequisites");
        let data_path = prerequisites.join("churn-classifier-data.yaml");
        let verifier_path = prerequisites.join("retention-guardrail-verifier.yaml");
        let model_path = fixture_root.join("model/card.yaml");
        let plan = run_cli_owned(vec![
            "declare".to_owned(),
            "--check".to_owned(),
            fixture_root
                .to_str()
                .expect("canonical fixture path is UTF-8")
                .to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ])
        .await;
        assert!(
            plan.status.success(),
            "{}",
            String::from_utf8_lossy(&plan.stderr)
        );
        let plan: Value = serde_json::from_slice(&plan.stdout).expect("check output is JSON");
        assert_eq!(plan["cards"].as_array().map(Vec::len), Some(8));

        let server = WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .start_bound()
            .await
            .expect("bound WyrdTestServer starts");
        let base_url = server
            .base_url()
            .expect("bound server exposes base URL")
            .to_owned();
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("canonical-directory-writer", &["editor"])
            .await
            .expect("journey writer bootstraps")
        else {
            panic!("journey bootstrap returned a non-user principal");
        };

        let Bootstrap::User { jwt: admin_jwt, .. } = server
            .bootstrap_user("canonical-directory-admin", &["admin"])
            .await
            .expect("journey admin bootstraps")
        else {
            panic!("journey bootstrap returned a non-user principal");
        };
        let connections = tempfile::tempdir().expect("connection bodies directory creates");
        for (file, body) in [
            (
                "slack.yaml",
                "provider: slack\nname: ops-slack\nworkspace_id: T0001\nbot_token: xoxb-cli-journey\n",
            ),
            (
                "pagerduty.yaml",
                "provider: pager_duty\nname: ops-pagerduty\nintegration_key: pd-cli-journey\n",
            ),
        ] {
            let body_path = connections.path().join(file);
            std::fs::write(&body_path, body).expect("connection body writes");
            let view = run_cli_json(
                vec![
                    "operator-connection".to_owned(),
                    "create".to_owned(),
                    "--body-file".to_owned(),
                    body_path
                        .to_str()
                        .expect("connection body path is UTF-8")
                        .to_owned(),
                    "--server".to_owned(),
                    base_url.clone(),
                ],
                &admin_jwt,
            )
            .await
            .expect("operator connection creates through the CLI");
            assert_eq!(view["status"], "active");
            assert!(!view.to_string().contains("cli-journey"), "{view}");
        }

        for (name, channel) in [
            (
                "ops-alerts",
                json!({"kind": "slack", "connection": "ops-slack", "channel_id": "C0123456789",
                       "text": "[{{verdict}}] {{verifier_ref}} failed on {{subject_ref}}: {{summary}}"}),
            ),
            (
                "retention-pager",
                json!({"kind": "pager_duty", "connection": "ops-pagerduty", "route": "retention",
                       "severity": "warning", "summary": "retention guardrail failed"}),
            ),
        ] {
            server
                .seed_destination(name, &channel)
                .await
                .expect("the workspace destination stores");
        }

        for path in [&data_path, &verifier_path, &model_path] {
            run_cli_json(
                vec![
                    "declare".to_owned(),
                    path.to_str()
                        .expect("prerequisite path is UTF-8")
                        .to_owned(),
                    "--server".to_owned(),
                    base_url.clone(),
                    "--format".to_owned(),
                    "json".to_owned(),
                ],
                &jwt,
            )
            .await
            .expect("canonical prerequisite applies");
        }

        let receipt = run_cli_json(
            vec![
                "declare".to_owned(),
                fixture_root
                    .to_str()
                    .expect("canonical fixture path is UTF-8")
                    .to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            &jwt,
        )
        .await
        .expect("canonical authored directory applies");
        assert_eq!(receipt["outcomes"].as_array().map(Vec::len), Some(9));
        wait_baseline_ready(
            &public_cards_client(&base_url, &jwt).await,
            json!({
                "kind": "Verifier",
                "name": "churn-classifier-drift",
                "version": "1.0.0",
            }),
        )
        .await;
        let service_ref = exact_root_ref(&receipt).expect("receipt root is an exact CardRef");
        assert_eq!(service_ref.kind, wyrd_spec::envelope::CardKind::Service);
        assert_eq!(service_ref.name.as_str(), "churn-response-service");

        let bundle = tempfile::tempdir().expect("canonical bundle destination creates");
        let summary = run_cli_json(
            exact_get_args(&service_ref, bundle.path(), &base_url)
                .expect("exact get arguments build"),
            &jwt,
        )
        .await
        .expect("canonical Service graph pulls");
        assert_eq!(summary["mode"], "complete");
        assert_eq!(summary["card_count"], 11);

        let metadata: Value = serde_yaml::from_slice(
            &std::fs::read(bundle.path().join("metadata.yaml"))
                .expect("canonical bundle metadata reads"),
        )
        .expect("canonical bundle metadata is YAML");
        let cards = metadata["cards"]
            .as_array()
            .expect("bundle metadata lists pulled cards");
        for (kind, name) in [
            ("Verifier", "churn-triage-check"),
            ("Verifier", "cohort-check"),
            ("Verifier", "churn-classifier-drift"),
            ("Verifier", "retention-guardrail"),
        ] {
            assert!(
                cards.iter().any(|card| {
                    card["card_ref"]["kind"] == kind && card["card_ref"]["name"] == name
                }),
                "pulled graph reaches {kind} {name}: {cards:?}"
            );
        }

        for (name, binding_owner, binding_count) in [
            ("churn-response-service", "Service", 2),
            ("retention-runbook", "Agent", 1),
        ] {
            let card = cards
                .iter()
                .find(|card| card["card_ref"]["name"] == name)
                .unwrap_or_else(|| panic!("bundle pulls the {binding_owner} {name}"));
            let card_path = bundle.path().join(
                card["card_path"]
                    .as_str()
                    .expect("bundle manifest records a card path"),
            );
            let document: Value =
                serde_yaml::from_slice(&std::fs::read(&card_path).expect("bundle card reads"))
                    .expect("bundle card is YAML");
            let bindings = document["spec"]["verified_by"]
                .as_array()
                .unwrap_or_else(|| panic!("{name} persisted its verified_by list"));
            assert_eq!(bindings.len(), binding_count, "{bindings:?}");
            for explicit in bindings {
                assert!(explicit["verifier"]["uid"].is_string(), "{explicit:?}");
                assert!(explicit.get("runs_on").is_none(), "{explicit:?}");
            }

            let relationships: Value = serde_yaml::from_slice(
                &std::fs::read(
                    bundle.path().join(
                        card["relationships_path"]
                            .as_str()
                            .expect("bundle manifest records a relationships path"),
                    ),
                )
                .expect("bundle relationships read"),
            )
            .expect("bundle relationships are YAML");
            let outbound = relationships["outbound_refs"]
                .as_array()
                .unwrap_or_else(|| panic!("{name} derived outbound relationships"));
            assert!(
                outbound
                    .iter()
                    .any(|edge| edge["ref"]["kind"] == "Verifier"),
                "{name} derived a Verifier edge: {outbound:?}"
            );
        }

        server.shutdown().await.expect("test server shuts down");
    }

    /// Prove real registry output pulls into runtime state and rejects metadata-only output.
    #[tokio::test]
    async fn multi_card_service_pull_publishes_complete_and_metadata_bundles() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let service_path = write_multi_card_service(&temp);
        let (server, base_url, storage_root, shutdown, serve_handle) = start_cli_server().await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-multi-card-writer", &["editor"])
            .await
            .expect("writer bootstraps")
        else {
            panic!("writer bootstrap returned a non-user principal");
        };
        let Bootstrap::User {
            jwt: denied_jwt, ..
        } = server
            .bootstrap_user("cli-multi-card-denied", &[])
            .await
            .expect("denied user bootstraps")
        else {
            panic!("denied bootstrap returned a non-user principal");
        };

        let cards = public_cards_client(&base_url, &jwt).await;
        for path in [
            temp.path().join("shared-prompt.yaml"),
            temp.path().join("model.yaml"),
            temp.path().join("agent-one.yaml"),
            temp.path().join("agent-two.yaml"),
        ] {
            cards
                .declare_from_path(&path)
                .await
                .expect("related Card declares through shared path API");
        }
        let declaration = cards
            .declare_from_path(&service_path)
            .await
            .expect("root Service declares through shared path API");
        let service_uid = declaration
            .root
            .uid
            .as_ref()
            .expect("service UID exists")
            .clone();
        let service_uid_string = service_uid.to_string();

        let superuser = server
            .pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens");
        let blob_uri: String =
            sqlx::query_scalar("SELECT card_blob_uri FROM wyrd.cards WHERE card_uid = $1")
                .bind(service_uid.as_uuid())
                .fetch_one(&superuser)
                .await
                .expect("service blob URI reads");
        let blob_path = storage_root.path().join(
            blob_uri
                .strip_prefix("wyrd://")
                .expect("service blob URI has the Wyrd scheme"),
        );
        let original_blob = std::fs::read(&blob_path).expect("service blob reads");
        let service_ref = json!({
            "kind": "Service",
            "name": "pulled-service",
            "version": "1.0.0",
            "uid": service_uid_string,
        });
        let service_ref_string = format!(
            "Service/pulled-service@1.0.0#{}",
            declaration.root.uid.as_ref().expect("service UID exists")
        );

        let mut cycle_blob: Value =
            serde_json::from_slice(&original_blob).expect("service blob JSON parses");
        cycle_blob["relationships"]["outbound"]
            .as_array_mut()
            .expect("service outbound relationship list exists")
            .push(Value::String(service_ref_string.clone()));
        cycle_blob["relationships"]["outbound_refs"]
            .as_array_mut()
            .expect("service typed relationship list exists")
            .push(json!({ "card_ref": service_ref, "alias": "self" }));
        std::fs::write(
            &blob_path,
            serde_json::to_vec(&cycle_blob).expect("cycle blob serializes"),
        )
        .expect("cycle blob writes");
        let cycle_dir = temp.path().join("cycle-service");
        let cycle = run_cli_owned_with_token(
            vec![
                "pull".to_owned(),
                "--kind".to_owned(),
                "Service".to_owned(),
                "--uid".to_owned(),
                service_uid_string.clone(),
                "--output-dir".to_owned(),
                cycle_dir.to_str().expect("cycle path is UTF-8").to_owned(),
                "--metadata-only".to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            Some(jwt.clone()),
        )
        .await;
        assert!(!cycle.status.success());
        assert_eq!(
            first_stderr_json(&cycle)["code"],
            "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
        );
        assert!(
            !first_stderr_json(&cycle)["message"]
                .as_str()
                .expect("cycle error message is a string")
                .is_empty()
        );
        assert!(!cycle_dir.exists());
        std::fs::write(&blob_path, &original_blob).expect("service blob restores");

        let model_uid: String = sqlx::query_scalar(
            "SELECT card_uid::text FROM wyrd.cards WHERE kind = 'Model' AND name = 'shared-model'",
        )
        .fetch_one(&superuser)
        .await
        .expect("model UID reads");
        let mut alias_blob: Value =
            serde_json::from_slice(&original_blob).expect("service blob JSON parses");
        alias_blob["relationships"]["outbound_refs"]
            .as_array_mut()
            .expect("service typed relationship list exists")
            .push(json!({
                "card_ref": {
                    "kind": "Model",
                    "name": "shared-model",
                    "version": "1.0.0",
                    "uid": model_uid.clone(),
                },
                "alias": "agent-one",
            }));
        let alias_dir = temp.path().join("alias-conflict-service");
        std::fs::write(
            &blob_path,
            serde_json::to_vec(&alias_blob).expect("alias blob serializes"),
        )
        .expect("alias blob writes");
        let alias_conflict = run_cli_owned_with_token(
            vec![
                "pull".to_owned(),
                "--kind".to_owned(),
                "Service".to_owned(),
                "--uid".to_owned(),
                service_uid_string.clone(),
                "--output-dir".to_owned(),
                alias_dir
                    .to_str()
                    .expect("alias conflict path is UTF-8")
                    .to_owned(),
                "--metadata-only".to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            Some(jwt.clone()),
        )
        .await;
        assert!(!alias_conflict.status.success());
        assert_eq!(
            first_stderr_json(&alias_conflict)["code"],
            "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
        );
        assert!(!alias_dir.exists());
        std::fs::write(&blob_path, &original_blob).expect("service blob restores");

        let denied_dir = temp.path().join("denied-service-pull");
        let denied = run_cli_owned_with_token(
            vec![
                "pull".to_owned(),
                "--kind".to_owned(),
                "Service".to_owned(),
                "--uid".to_owned(),
                service_uid_string.clone(),
                "--output-dir".to_owned(),
                denied_dir
                    .to_str()
                    .expect("denied path is UTF-8")
                    .to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            Some(denied_jwt),
        )
        .await;
        assert_eq!(denied.status.code(), Some(77));
        assert_eq!(first_stderr_json(&denied)["status"], 403);
        assert!(!denied_dir.exists());

        let full_dir = temp.path().join("full-service");
        let full = run_cli_owned_with_token(
            vec![
                "pull".to_owned(),
                "--kind".to_owned(),
                "Service".to_owned(),
                "--uid".to_owned(),
                service_uid_string.clone(),
                "--output-dir".to_owned(),
                full_dir.to_str().expect("full path is UTF-8").to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            Some(jwt.clone()),
        )
        .await;
        assert!(
            full.status.success(),
            "{}",
            String::from_utf8_lossy(&full.stderr)
        );
        let full_summary: Value = serde_json::from_slice(&full.stdout).expect("full JSON");
        assert_eq!(full_summary["mode"], "complete");
        assert_eq!(full_summary["card_count"], 5);
        assert_eq!(full_summary["artifact_count"], 2);
        assert_eq!(full_summary["downloaded_artifact_count"], 2);
        assert_eq!(
            std::fs::read(full_dir.join("cards/model/artifacts/model.bin"))
                .expect("model payload reads"),
            b"shared-model-artifact"
        );
        assert_eq!(
            std::fs::read(
                full_dir.join("cards/Prompt-shared-prompt-1.0.0/artifacts/shared-prompt.txt")
            )
            .expect("prompt payload reads"),
            b"shared-prompt-artifact"
        );
        let manifest: Value = serde_yaml::from_reader(
            std::fs::File::open(full_dir.join("metadata.yaml")).expect("full manifest opens"),
        )
        .expect("full manifest reads");
        let prompt_manifest = manifest["cards"]
            .as_array()
            .expect("manifest cards")
            .iter()
            .find(|card| card["card_ref"]["kind"] == "Prompt")
            .expect("prompt manifest exists");
        assert!(
            prompt_manifest["aliases"]
                .as_array()
                .expect("prompt aliases")
                .iter()
                .any(|alias| alias == "prompt")
        );

        let state = WyrdState::from_path(&full_dir)
            .expect("registry-produced complete bundle loads as WyrdState");
        assert_eq!(state.root_ref(), &declaration.root);
        assert_eq!(state.service().kind, wyrd_spec::envelope::CardKind::Service);
        assert_eq!(
            state
                .card_ref("model")
                .expect("model alias resolves")
                .uid
                .as_ref()
                .map(ToString::to_string),
            Some(model_uid.clone()),
        );
        assert_eq!(
            state.aliases().collect::<Vec<_>>(),
            vec![
                "Prompt-shared-prompt-1.0.0",
                "agent-one",
                "agent-two",
                "model",
                "prompt",
                "root",
            ],
        );

        let (model_dir, model_artifacts) = published_artifacts(&state, "model");
        let model_payload = model_dir.join(&model_artifacts[0].relative_path);
        let expected_model_digest = base64::engine::general_purpose::STANDARD
            .encode(sha2::Sha256::digest(b"shared-model-artifact"));
        assert_eq!(model_artifacts.len(), 1);
        assert_eq!(model_artifacts[0].relative_path, "model.bin");
        assert_eq!(
            usize::try_from(model_artifacts[0].size_bytes).expect("manifest size is non-negative"),
            b"shared-model-artifact".len()
        );
        assert_eq!(model_artifacts[0].sha256, expected_model_digest);
        assert_eq!(
            model_artifacts[0].content_type.as_deref(),
            Some("application/octet-stream")
        );
        assert!(model_payload.is_absolute());
        assert!(
            model_payload
                .starts_with(std::fs::canonicalize(&full_dir).expect("bundle canonicalizes"))
        );
        assert_eq!(
            std::fs::read(&model_payload).expect("verified model artifact reads"),
            b"shared-model-artifact",
        );

        let metadata_dir = temp.path().join("metadata-service");
        let metadata = run_cli_owned_with_token(
            vec![
                "pull".to_owned(),
                "--kind".to_owned(),
                "Service".to_owned(),
                "--uid".to_owned(),
                service_uid_string.clone(),
                "--output-dir".to_owned(),
                metadata_dir
                    .to_str()
                    .expect("metadata path is UTF-8")
                    .to_owned(),
                "--metadata-only".to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            Some(jwt.clone()),
        )
        .await;
        assert!(
            metadata.status.success(),
            "{}",
            String::from_utf8_lossy(&metadata.stderr)
        );
        let metadata_summary: Value =
            serde_json::from_slice(&metadata.stdout).expect("metadata JSON");
        assert_eq!(metadata_summary["mode"], "metadata");
        assert_eq!(metadata_summary["card_count"], 5);
        assert!(
            !metadata_dir
                .join("cards/model/artifacts/model.bin")
                .exists()
        );
        assert!(metadata_dir.join("cards/model/artifacts.yaml").exists());
        let error = WyrdState::from_path(&metadata_dir)
            .expect_err("metadata-only producer output is not runtime state");
        assert_eq!(error.code(), "WYRD_SDK_400_UNHYDRATED_ARTIFACT");

        sqlx::query(
            "UPDATE wyrd.cards SET status = 'deleted' \
             WHERE kind = 'Prompt' AND name = 'shared-prompt' \
               AND version = '1.0.0'",
        )
        .execute(&superuser)
        .await
        .expect("related prompt becomes unavailable");

        let missing_dir = temp.path().join("missing-related");
        let missing = run_cli_owned_with_token(
            vec![
                "pull".to_owned(),
                "--kind".to_owned(),
                "Service".to_owned(),
                "--uid".to_owned(),
                service_uid_string,
                "--output-dir".to_owned(),
                missing_dir
                    .to_str()
                    .expect("missing path is UTF-8")
                    .to_owned(),
                "--metadata-only".to_owned(),
                "--server".to_owned(),
                base_url,
                "--format".to_owned(),
                "json".to_owned(),
            ],
            Some(jwt),
        )
        .await;
        assert_eq!(missing.status.code(), Some(66));
        assert_eq!(first_stderr_json(&missing)["status"], 404);
        assert!(!missing_dir.exists());

        stop_cli_server(server, shutdown, serve_handle).await;
    }

    /// Parse one CLI run as a JSON-mode failure: empty stdout, exactly one
    /// error document as the whole of stderr, and the expected exit code.
    ///
    /// # Panics
    /// Panics when stdout is written, stderr is not one JSON document, or
    /// the exit code differs.
    fn json_failure(output: &Output, exit: i32) -> Value {
        assert_eq!(
            output.status.code(),
            Some(exit),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty(), "a failure prints no result");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
            panic!(
                "stderr is not one JSON document ({error}): {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert_eq!(error["kind"], "wyrd_cli_error");
        for field in ["code", "title", "message", "remediation"] {
            assert!(error[field].is_string(), "{field} missing: {error}");
        }
        error
    }

    /// Every final Card command in JSON mode prints one typed result on
    /// stdout or one structured error on stderr: usage errors, offline check
    /// failures, missing credentials, denied reads, and successful declare,
    /// get, and pull. No run echoes the bearer token.
    ///
    /// # Panics
    /// Panics when a stream holds more or less than its one document, an
    /// error loses its catalog code, or a credential reaches output.
    #[tokio::test(flavor = "multi_thread")]
    async fn json_results_and_errors_are_machine_readable() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let path = write_prompt(&temp);
        let path = path.to_str().expect("prompt path is UTF-8").to_owned();
        let bundle = temp.path().join("bundle");
        let bundle = bundle.to_str().expect("bundle path is UTF-8").to_owned();

        let unknown = run_cli_async!("get", "--format", "json", "--bogus");
        let unknown = json_failure(&unknown, 64);
        assert_eq!(unknown["code"], "WYRD_CLI_400_USAGE");
        assert_eq!(unknown["details"]["argument"], "--bogus");
        let missing = run_cli_async!("pull", "--kind", "Prompt", "--format=json");
        let missing = json_failure(&missing, 64);
        assert_eq!(missing["code"], "WYRD_CLI_400_USAGE");
        assert!(
            missing["message"]
                .as_str()
                .is_some_and(|message| message.contains("--output-dir")),
            "{missing}"
        );
        let human = run_cli_async!("get", "--bogus");
        assert_eq!(human.status.code(), Some(64));
        assert!(String::from_utf8_lossy(&human.stderr).contains("Usage:"));

        let absent = temp.path().join("absent.yaml");
        let check = run_cli_async!(
            "declare",
            "--check",
            absent.to_str().expect("UTF-8"),
            "--format",
            "json"
        );
        let check = json_failure(&check, 64);
        assert_eq!(check["code"], "WYRD_CLI_400_CARD_LOAD");
        assert!(check["details"]["diagnostics"].is_array(), "{check}");

        let (server, base_url, _storage_root, shutdown, serve_handle) = start_cli_server().await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-json-writer", &["editor"])
            .await
            .expect("writer bootstraps")
        else {
            panic!("writer bootstrap returned a non-user principal");
        };
        let Bootstrap::User {
            jwt: denied_jwt, ..
        } = server
            .bootstrap_user("cli-json-denied", &[])
            .await
            .expect("denied user bootstraps")
        else {
            panic!("denied bootstrap returned a non-user principal");
        };

        let anonymous = run_cli_async!("declare", &path, "--server", &base_url, "--format", "json");
        let anonymous = json_failure(&anonymous, 77);
        assert_eq!(anonymous["code"], "WYRD_CLI_401_NO_CREDENTIALS");

        let declared = run_cli_async_with_token!(
            &jwt, "declare", &path, "--server", &base_url, "--format", "json"
        );
        assert!(
            declared.status.success(),
            "{}",
            String::from_utf8_lossy(&declared.stderr)
        );
        assert!(declared.stderr.is_empty(), "success writes no stderr");
        let receipt: Value = serde_json::from_slice(&declared.stdout).expect("one receipt");
        let uid = receipt["root"]["uid"]
            .as_str()
            .expect("receipt has the root UID")
            .to_owned();

        let denied_run = run_cli_async_with_token!(
            &denied_jwt,
            "get",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--server",
            &base_url,
            "--format",
            "json"
        );
        let denied = json_failure(&denied_run, 77);
        assert_eq!(denied["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
        assert_eq!(denied["status"], 403);

        let got = run_cli_async_with_token!(
            &jwt, "get", "--kind", "Prompt", "--uid", &uid, "--server", &base_url, "--format",
            "json"
        );
        assert!(got.status.success() && got.stderr.is_empty());
        let card: Value = serde_json::from_slice(&got.stdout).expect("one envelope");
        assert_eq!(card["metadata"]["uid"], uid);

        let pulled = run_cli_async_with_token!(
            &jwt,
            "pull",
            "--kind",
            "Prompt",
            "--uid",
            &uid,
            "--output-dir",
            &bundle,
            "--server",
            &base_url,
            "--format",
            "json"
        );
        assert!(pulled.status.success() && pulled.stderr.is_empty());
        let summary: Value = serde_json::from_slice(&pulled.stdout).expect("one summary");
        assert_eq!(summary["mode"], "complete");

        let logs = tempfile::tempdir().expect("log config home creates");
        let get_args = |server: &str| {
            ["get", "--kind", "Prompt", "--uid", &uid, "--server", server]
                .into_iter()
                .chain(["--format", "json"])
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let logged = run_cli_logged(get_args(&base_url), &jwt, logs.path()).await;
        assert!(
            logged.status.success() && logged.stderr.is_empty(),
            "requested tracing reached stderr: {}",
            String::from_utf8_lossy(&logged.stderr)
        );
        let card: Value = serde_json::from_slice(&logged.stdout).expect("one logged envelope");
        assert_eq!(card["metadata"]["uid"], uid);
        let synthetic = "synthetic-unreachable-credential";
        let unreachable =
            run_cli_logged(get_args("http://127.0.0.1:1"), synthetic, logs.path()).await;
        // A bearer's first request asks the unreachable server for its
        // workspace, so the failure is the transport's own EX_UNAVAILABLE.
        json_failure(&unreachable, 69);
        let log = std::fs::read_to_string(logs.path().join("logs/cli.log"))
            .expect("requested tracing is retained in the CLI diagnostic log");
        assert!(
            log.contains("127.0.0.1:1"),
            "unreachable attempt is logged: {log}"
        );
        assert!(
            !log.contains(&jwt) && !log.contains(synthetic),
            "a credential reached the diagnostic log"
        );

        for output in [&declared, &denied_run, &got, &pulled, &logged, &unreachable] {
            let streams = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
            let streams = String::from_utf8_lossy(&streams);
            assert!(
                !streams.contains(&jwt) && !streams.contains(&denied_jwt),
                "a credential reached CLI output"
            );
        }
        stop_cli_server(server, shutdown, serve_handle).await;
    }

    /// Run `arguments` as `token` with stdout attached to a fresh
    /// pseudo-terminal, the condition under which a progress renderer paints,
    /// and return the exit status, the terminal's bytes with its `\r\n`
    /// line discipline folded back to `\n`, and the piped stderr.
    ///
    /// # Panics
    /// Panics when the pseudo-terminal cannot be opened or the subprocess
    /// cannot start or be awaited.
    async fn run_cli_on_terminal(
        arguments: Vec<String>,
        token: &str,
    ) -> (std::process::ExitStatus, Vec<u8>, Vec<u8>) {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        use std::io::Read as _;
        use std::os::unix::ffi::OsStrExt as _;

        let token = token.to_owned();
        tokio::task::spawn_blocking(move || {
            let controller =
                openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("pseudo-terminal opens");
            grantpt(&controller).expect("pseudo-terminal is granted");
            unlockpt(&controller).expect("pseudo-terminal unlocks");
            let name = ptsname(&controller, Vec::new()).expect("pseudo-terminal has a name");
            let terminal = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(std::ffi::OsStr::from_bytes(name.as_bytes()))
                .expect("pseudo-terminal device opens");
            let mut command = cli_command(Some(&token));
            command
                .args(arguments)
                .stdin(std::process::Stdio::null())
                .stdout(terminal)
                .stderr(std::process::Stdio::piped());
            let child = command.spawn().expect("wyrd command starts");
            drop(command);
            let reader = std::thread::spawn(move || {
                let mut controller = std::fs::File::from(controller);
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 4096];
                // The read ends with EOF or EIO once the child's terminal closes.
                while let Ok(read @ 1..) = controller.read(&mut buffer) {
                    bytes.extend_from_slice(&buffer[..read]);
                }
                bytes
            });
            let output = child.wait_with_output().expect("wyrd command completes");
            let stdout = reader.join().expect("terminal reader joins");
            let stdout = String::from_utf8_lossy(&stdout).replace("\r\n", "\n");
            (output.status, stdout.into_bytes(), output.stderr)
        })
        .await
        .expect("CLI subprocess joins")
    }

    /// Complete `wyrd pull --format json` on a terminal stdout prints only its
    /// one JSON summary, and a refused artifact transfer prints nothing on
    /// stdout while the previously published bundle stays usable.
    ///
    /// The pull runs with stdout attached to a pseudo-terminal because a
    /// progress renderer paints only to a terminal; the refusal tampers with
    /// the stored artifact bytes so the transfer starts and then fails
    /// verification.
    ///
    /// # Panics
    /// Panics when the embedded server, public CLI declaration, either pull's
    /// stream contract, the metadata-only read, or the retained artifact
    /// bytes differ from that contract.
    ///
    /// # Cancellation
    /// Cancellation can leave the isolated test server awaiting shutdown, but
    /// the graph puller removes its unpublished staging bundle on failure.
    #[tokio::test]
    async fn terminal_json_pull_prints_only_its_result() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let path = write_prompt(&temp);
        let destination = temp.path().join("pulled");
        let metadata_only = temp.path().join("metadata-only");
        let (server, base_url, storage_root, shutdown, serve_handle) = start_cli_server().await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-get-progress", &["editor"])
            .await
            .expect("writer bootstraps")
        else {
            panic!("writer bootstrap returned a non-user principal");
        };
        let receipt = run_cli_json(
            vec![
                "declare".to_owned(),
                path.to_str().expect("prompt path is UTF-8").to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ],
            &jwt,
        )
        .await
        .expect("CLI declare succeeds");
        let uid = receipt["root"]["uid"]
            .as_str()
            .expect("declare receipt has Card UID")
            .to_owned();
        let pull_args = vec![
            "pull".to_owned(),
            "--kind".to_owned(),
            "Prompt".to_owned(),
            "--uid".to_owned(),
            uid.clone(),
            "--output-dir".to_owned(),
            destination
                .to_str()
                .expect("pull destination is UTF-8")
                .to_owned(),
            "--server".to_owned(),
            base_url.clone(),
            "--format".to_owned(),
            "json".to_owned(),
        ];
        let (status, stdout, stderr) = run_cli_on_terminal(pull_args.clone(), &jwt).await;
        assert!(status.success(), "{}", String::from_utf8_lossy(&stderr));
        assert!(stderr.is_empty(), "success writes no stderr");
        let summary: Value = serde_json::from_slice(&stdout).unwrap_or_else(|error| {
            panic!(
                "terminal stdout is not one JSON document ({error}): {:?}",
                String::from_utf8_lossy(&stdout)
            )
        });
        assert_eq!(summary["mode"], "complete");
        let pulled_artifact = destination.join("cards/root/artifacts/prompt.txt");
        assert_eq!(
            std::fs::read(&pulled_artifact).expect("pulled artifact reads"),
            b"cli-card-artifact"
        );

        let superuser = server
            .pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens");
        let storage_path: String = sqlx::query_scalar(
            "SELECT storage_path FROM wyrd.storage_multipart_uploads \
              WHERE card_uid = $1 AND status = 'completed'",
        )
        .bind(&uid)
        .fetch_one(&superuser)
        .await
        .expect("artifact storage path reads");
        std::fs::write(
            storage_root
                .path()
                .join(storage_path.trim_start_matches("wyrd://")),
            b"cli-card-XXXXXXXX",
        )
        .expect("stored artifact bytes corrupt with the same length");
        let (status, stdout, stderr) = run_cli_on_terminal(pull_args, &jwt).await;
        assert_eq!(
            status.code(),
            Some(74),
            "{}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            stdout.is_empty(),
            "a refused transfer paints nothing on stdout: {:?}",
            String::from_utf8_lossy(&stdout)
        );
        let refusal: Value = serde_json::from_slice(&stderr).expect("stderr is one JSON error");
        assert_eq!(refusal["code"], "WYRD_REGISTRY_507_ARTIFACT_VERIFY_FAILED");
        assert_eq!(
            std::fs::read(&pulled_artifact).expect("prior bundle artifact still reads"),
            b"cli-card-artifact",
            "the previously published bundle is preserved"
        );

        let metadata = run_cli_json(
            vec![
                "pull".to_owned(),
                "--kind".to_owned(),
                "Prompt".to_owned(),
                "--uid".to_owned(),
                uid,
                "--output-dir".to_owned(),
                metadata_only
                    .to_str()
                    .expect("metadata destination is UTF-8")
                    .to_owned(),
                "--metadata-only".to_owned(),
                "--server".to_owned(),
                base_url,
                "--format".to_owned(),
                "json".to_owned(),
            ],
            &jwt,
        )
        .await
        .expect("metadata-only pull succeeds without artifact download");
        assert_eq!(metadata["mode"], "metadata");
        assert!(
            !metadata_only
                .join("cards/root/artifacts/prompt.txt")
                .exists()
        );
        stop_cli_server(server, shutdown, serve_handle).await;
    }

    /// Write `contents` to `name` under `dir` and return the path as UTF-8.
    ///
    /// # Panics
    /// Panics when the file cannot be written or its path is not UTF-8.
    fn write_fixture(dir: &Path, name: &str, contents: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, contents).expect("CLI fixture writes");
        path.to_str().expect("CLI fixture path is UTF-8").to_owned()
    }

    /// The CLI enforces the shared Verifier contract against a real server.
    ///
    /// `plan` and `declare` refuse the retired `kind: Drift` and `kind: Eval`
    /// Cards with the loader's stable envelope diagnostic and leave no Card on
    /// the server; building-block `kind: Verifier` Cards with a drift check
    /// and an assert check declare.
    ///
    /// # Panics
    /// Panics when the server fails to start or stop, a bootstrap fails, a
    /// CLI invocation's exit status or stable code differs, or a refused Card
    /// is readable afterwards.
    #[tokio::test]
    async fn cli_enforces_the_verifier_card_contract() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let server = WyrdTestServer::start_bound()
            .await
            .expect("bound WyrdTestServer starts");
        let base_url = server
            .base_url()
            .expect("bound server exposes base URL")
            .to_owned();
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-verifier-contract-admin", &["admin"])
            .await
            .expect("journey admin bootstraps")
        else {
            panic!("journey bootstrap returned a non-user principal");
        };
        let declare = |path: &str| {
            vec![
                "declare".to_owned(),
                path.to_owned(),
                "--server".to_owned(),
                base_url.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ]
        };

        for kind in ["Drift", "Eval"] {
            let name = format!("cli-retired-{}", kind.to_lowercase());
            let path = write_fixture(
                temp.path(),
                &format!("{name}.yaml"),
                &format!(
                    "apiVersion: wyrd/v1\nkind: {kind}\nmetadata:\n  name: {name}\n  version: 1.0.0\nspec: {{}}\n"
                ),
            );
            let plan = run_cli_owned(vec![
                "declare".to_owned(),
                "--check".to_owned(),
                path.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ])
            .await;
            assert_eq!(plan.status.code(), Some(64), "{kind}");
            let error: Value = serde_json::from_slice(&plan.stderr).expect("check error is JSON");
            assert_eq!(
                error["details"]["diagnostics"][0]["code"], "WYRD_LOADER_400_INVALID_ENVELOPE",
                "{kind}: {error}"
            );
            let refused = run_cli_owned_with_token(declare(&path), Some(jwt.clone())).await;
            assert_eq!(refused.status.code(), Some(64), "{kind}");
            assert_eq!(
                first_stderr_json(&refused)["code"],
                "WYRD_CLI_400_CARD_LOAD",
                "{kind}"
            );
            let mut conn = server
                .tenant_conn_for(server.data_tenant_id())
                .await
                .expect("tenant connection opens");
            let cards: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.cards WHERE name = $1")
                .bind(&name)
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("card count reads");
            conn.commit().await.expect("assertion transaction commits");
            assert_eq!(
                cards, 0,
                "the retired {kind} Card never reaches the registry"
            );
        }

        for (name, contents) in [
            (
                "cli-custom-verifier",
                "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: cli-custom-verifier\n  version: 1.0.0\nspec:\n  inputs:\n    current:\n      type: samples\n      features: [score]\n  requirements:\n    - id: score-stable\n      statement: The score stays near its baseline.\n      check:\n        kind: drift\n        on: inputs.current\n        method: Custom\n        signal:\n          kind: Metric\n          name: score\n        condition:\n          kind: Statistical\n        profile:\n          kind: Custom\n          metric_name: score\n          baseline_value: 1.0\n          alert_threshold: 0.5\n",
            ),
            (
                "cli-answer-verifier",
                "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: cli-answer-verifier\n  version: 1.0.0\nspec:\n  inputs:\n    answer:\n      type: json\n  requirements:\n    - id: answered\n      statement: The agent produced an answer.\n      check:\n        kind: assert\n        path: inputs.answer\n        operator: is_not_null\n",
            ),
        ] {
            let path = write_fixture(temp.path(), &format!("{name}.yaml"), contents);
            let receipt = run_cli_json(declare(&path), &jwt)
                .await
                .unwrap_or_else(|error| panic!("{name} applies: {error}"));
            assert_eq!(receipt["root"]["name"], name, "{receipt}");
        }

        server.shutdown().await.expect("test server shuts down");
    }

    /// Secrets the connection journey sends; none may reach argv or output.
    const CONNECTION_SECRETS: [&str; 6] = [
        "xoxb-cli-conn-secret",
        "xoxb-cli-conn-rotated",
        "pd-cli-conn-secret",
        "pd-cli-conn-rotated",
        "http-cli-conn-secret",
        "http-cli-conn-rotated",
    ];

    /// Run one `operator-connection` verb with `token` and prove neither its
    /// argv nor its output carries a journey secret.
    ///
    /// # Panics
    /// Panics when a secret appears in argv, stdout, or stderr.
    async fn connection_cli(arguments: Vec<String>, token: &str) -> Output {
        for argument in &arguments {
            for secret in CONNECTION_SECRETS {
                assert!(!argument.contains(secret), "secret in argv: {arguments:?}");
            }
        }
        let output = run_cli_owned_with_token(arguments, Some(token.to_owned())).await;
        let rendered = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for secret in CONNECTION_SECRETS {
            assert!(
                !rendered.contains(secret),
                "secret in CLI output: {rendered}"
            );
        }
        output
    }

    /// Decode a successful `operator-connection` verb's JSON stdout.
    ///
    /// # Panics
    /// Panics when the verb failed or printed something other than JSON.
    fn connection_json(what: &str, output: &Output) -> Value {
        assert!(
            output.status.success(),
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("connection output is JSON")
    }

    /// A tenant administrator manages Slack, PagerDuty, and HTTP Operator
    /// connections through the CLI against a real server.
    ///
    /// Each provider is created from a body file, rotated from a body file
    /// without changing its identity, and read back redacted; `list` returns
    /// exactly the three; the HTTP connection is disabled and re-enabled with
    /// a status patch, and its encryption is renewed while disabled without
    /// re-enabling it. A writer is refused creation, and another tenant's
    /// administrator gets the stable not-found refusal on read, rotate,
    /// disable, and renewal. No secret ever appears in argv, stdout, or stderr.
    ///
    /// # Panics
    /// Panics when the server fails to start or stop, a bootstrap fails, a
    /// verb's status or redacted view differs, or a secret leaks.
    #[tokio::test]
    async fn cli_manages_redacted_operator_connections() {
        let bodies = tempfile::tempdir().expect("connection bodies directory creates");
        let server = WyrdTestServer::start_bound()
            .await
            .expect("bound WyrdTestServer starts");
        let base_url = server
            .base_url()
            .expect("bound server exposes base URL")
            .to_owned();
        let Bootstrap::User { jwt: admin, .. } = server
            .bootstrap_user("cli-connection-admin", &["admin"])
            .await
            .expect("journey admin bootstraps")
        else {
            panic!("journey bootstrap returned a non-user principal");
        };
        let verb = |verb: &str, extra: &[&str]| {
            let mut arguments = vec!["operator-connection".to_owned(), verb.to_owned()];
            arguments.extend(extra.iter().map(|argument| (*argument).to_owned()));
            arguments.extend(["--server".to_owned(), base_url.clone()]);
            arguments
        };

        let mut ids = Vec::new();
        for (provider, create, rotate) in [
            (
                "slack",
                format!(
                    "provider: slack\nname: cli-slack\nworkspace_id: T0001\nbot_token: {}\n",
                    CONNECTION_SECRETS[0]
                ),
                format!("provider: slack\nbot_token: {}\n", CONNECTION_SECRETS[1]),
            ),
            (
                "pager_duty",
                format!(
                    "provider: pager_duty\nname: cli-pagerduty\nintegration_key: {}\n",
                    CONNECTION_SECRETS[2]
                ),
                format!(
                    "provider: pager_duty\nintegration_key: {}\n",
                    CONNECTION_SECRETS[3]
                ),
            ),
            (
                "http",
                format!(
                    "provider: http\nname: cli-http\norigin: https://hooks.example.com\nauth:\n  scheme: bearer\n  token: {}\n",
                    CONNECTION_SECRETS[4]
                ),
                format!(
                    "provider: http\nauth:\n  scheme: header\n  name: X-Api-Key\n  value: {}\n",
                    CONNECTION_SECRETS[5]
                ),
            ),
        ] {
            let create_path = write_fixture(bodies.path(), &format!("{provider}.yaml"), &create);
            let created = connection_json(
                provider,
                &connection_cli(verb("create", &["--body-file", &create_path]), &admin).await,
            );
            assert_eq!(created["provider"], provider, "{created}");
            assert_eq!(created["status"], "active", "{created}");
            let id = created["connection_id"]
                .as_str()
                .expect("connection_id is a string")
                .to_owned();
            let rotate_path =
                write_fixture(bodies.path(), &format!("{provider}-rotate.yaml"), &rotate);
            let rotated = connection_json(
                provider,
                &connection_cli(
                    verb(
                        "update",
                        &["--connection-id", &id, "--body-file", &rotate_path],
                    ),
                    &admin,
                )
                .await,
            );
            assert_eq!(rotated["connection_id"], id.as_str(), "{rotated}");
            let read = connection_json(
                provider,
                &connection_cli(verb("get", &["--connection-id", &id]), &admin).await,
            );
            assert_eq!(read, rotated, "a read returns the rotated redacted view");
            ids.push(id);
        }
        let http = ids.last().expect("HTTP connection was created").clone();
        let read = connection_json(
            "http",
            &connection_cli(verb("get", &["--connection-id", &http]), &admin).await,
        );
        assert_eq!(
            read["auth"],
            json!({ "scheme": "header", "name": "X-Api-Key" }),
            "only the nonsecret HTTP authority is read back: {read}"
        );

        let listed = connection_json("list", &connection_cli(verb("list", &[]), &admin).await);
        let mut listed_ids: Vec<&str> = listed
            .as_array()
            .expect("list prints an array")
            .iter()
            .filter_map(|connection| connection["connection_id"].as_str())
            .collect();
        listed_ids.sort_unstable();
        let mut expected: Vec<&str> = ids.iter().map(String::as_str).collect();
        expected.sort_unstable();
        assert_eq!(listed_ids, expected, "{listed}");

        let disabled = connection_json(
            "disable",
            &connection_cli(verb("disable", &["--connection-id", &http]), &admin).await,
        );
        assert_eq!(disabled["status"], "disabled", "{disabled}");
        let renewed = connection_json(
            "renew-encryption",
            &connection_cli(
                verb("renew-encryption", &["--connection-id", &http]),
                &admin,
            )
            .await,
        );
        assert_eq!(
            (&renewed["connection_id"], &renewed["status"]),
            (&json!(http), &json!("disabled")),
            "renewal keeps the identity and does not re-enable: {renewed}"
        );
        let enable_path = write_fixture(
            bodies.path(),
            "http-enable.yaml",
            "provider: http\nstatus: active\n",
        );
        let enabled = connection_json(
            "re-enable",
            &connection_cli(
                verb(
                    "update",
                    &["--connection-id", &http, "--body-file", &enable_path],
                ),
                &admin,
            )
            .await,
        );
        assert_eq!(enabled["status"], "active", "{enabled}");
        assert_eq!(enabled["connection_id"], http.as_str());

        let Bootstrap::User { jwt: writer, .. } = server
            .bootstrap_user("cli-connection-writer", &["editor"])
            .await
            .expect("journey writer bootstraps")
        else {
            panic!("journey bootstrap returned a non-user principal");
        };
        let writer_create = write_fixture(
            bodies.path(),
            "writer.yaml",
            &format!(
                "provider: pager_duty\nname: cli-writer-pd\nintegration_key: {}\n",
                CONNECTION_SECRETS[2]
            ),
        );
        let denied =
            connection_cli(verb("create", &["--body-file", &writer_create]), &writer).await;
        assert!(!denied.status.success());
        assert!(
            String::from_utf8_lossy(&denied.stderr).contains("WYRD_PERMISSION_403_DENIED_RBAC"),
            "an under-privileged mutation is refused: {}",
            String::from_utf8_lossy(&denied.stderr)
        );

        let other_tenant = server
            .seed_tenant("cli-connection-other")
            .await
            .expect("second tenant seeds");
        let foreign = server
            .bootstrap_service_in_tenant(other_tenant, "cli-connection-foreign", &["admin"])
            .await
            .expect("foreign admin bootstraps");
        let foreign = server
            .exchange_api_key(foreign.api_key().expect("a service carries a key"))
            .await
            .expect("foreign key exchanges");
        let slack_rotate = bodies.path().join("slack-rotate.yaml");
        let slack_rotate = slack_rotate.to_str().expect("body path is UTF-8");
        for arguments in [
            verb("get", &["--connection-id", &http]),
            verb(
                "update",
                &["--connection-id", &ids[0], "--body-file", slack_rotate],
            ),
            verb("disable", &["--connection-id", &http]),
            verb("renew-encryption", &["--connection-id", &http]),
        ] {
            let refused = connection_cli(arguments.clone(), &foreign).await;
            assert!(!refused.status.success(), "{arguments:?}");
            assert!(
                String::from_utf8_lossy(&refused.stderr)
                    .contains("WYRD_OPERATOR_404_CONNECTION_NOT_FOUND"),
                "{arguments:?}: {}",
                String::from_utf8_lossy(&refused.stderr)
            );
        }
        let still = connection_json(
            "pull",
            &connection_cli(verb("get", &["--connection-id", &http]), &admin).await,
        );
        assert_eq!(
            still["status"], "active",
            "a foreign disable leaves the connection untouched"
        );
        server.shutdown().await.expect("test server shuts down");
    }

    /// Cards are addressed by kind, name, and version alone: a declared
    /// Prompt reads back through `get`, `latest`, and `list` without a space,
    /// its reference text is `Kind/name@version#uid`, the removed `--space`
    /// flag is a usage error, and an envelope or reference carrying `space`
    /// is refused locally with a diagnostic naming the field.
    ///
    /// # Panics
    /// Panics when the server cannot start, a command exits unexpectedly, or
    /// any output carries or accepts `space`.
    #[tokio::test]
    async fn flat_card_identity_round_trip() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let path = write_prompt(&temp);
        let (server, base_url, _storage_root, shutdown, serve_handle) = start_cli_server().await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-flat-identity-writer", &["editor"])
            .await
            .expect("writer bootstraps")
        else {
            panic!("writer bootstrap returned a non-user principal");
        };

        let declared = run_cli_async_with_token!(
            &jwt,
            "declare",
            path.to_str().expect("prompt path is UTF-8"),
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            declared.status.success(),
            "{}",
            String::from_utf8_lossy(&declared.stderr)
        );
        let receipt: Value = serde_json::from_slice(&declared.stdout).expect("receipt is JSON");
        assert!(receipt["root"].get("space").is_none(), "{receipt}");
        let uid = receipt["root"]["uid"]
            .as_str()
            .expect("receipt contains a root UID")
            .to_owned();

        let got = run_cli_async_with_token!(
            &jwt,
            "get",
            "--kind",
            "Prompt",
            "--name",
            "cli-prompt",
            "--version",
            "1.0.0",
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            got.status.success(),
            "{}",
            String::from_utf8_lossy(&got.stderr)
        );
        let envelope: Value = serde_json::from_slice(&got.stdout).expect("envelope is JSON");
        assert_eq!(envelope["metadata"]["uid"], uid);
        assert!(envelope["metadata"].get("space").is_none(), "{envelope}");

        let latest = run_cli_async_with_token!(
            &jwt,
            "latest",
            "--kind",
            "Prompt",
            "--name",
            "cli-prompt",
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            latest.status.success(),
            "{}",
            String::from_utf8_lossy(&latest.stderr)
        );
        let resolved: CardRef = serde_json::from_value(
            serde_json::from_slice::<Value>(&latest.stdout).expect("latest output is JSON")["card_ref"]
                .clone(),
        )
        .expect("latest names a CardRef");
        assert_eq!(
            resolved.to_string(),
            format!("Prompt/cli-prompt@1.0.0#{uid}")
        );

        let listed = run_cli_async_with_token!(
            &jwt,
            "list",
            "--kind",
            "Prompt",
            "--name",
            "cli-prompt",
            "--server",
            &base_url,
            "--format",
            "json",
        );
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let listed: Value = serde_json::from_slice(&listed.stdout).expect("list output is JSON");
        let items = listed["items"].as_array().expect("list items");
        assert_eq!(items.len(), 1);
        assert!(items[0].get("space").is_none(), "{listed}");

        for verb in ["get", "list", "latest"] {
            let refused = run_cli_async_with_token!(
                &jwt,
                verb,
                "--kind",
                "Prompt",
                "--space",
                "default",
                "--name",
                "cli-prompt",
                "--server",
                &base_url,
            );
            assert_eq!(refused.status.code(), Some(64), "{verb} accepted --space");
            assert!(
                String::from_utf8_lossy(&refused.stderr).contains("unexpected argument '--space'"),
                "{verb}: {}",
                String::from_utf8_lossy(&refused.stderr)
            );
        }

        let spaced_metadata = temp.path().join("spaced-metadata.yaml");
        std::fs::write(
            &spaced_metadata,
            "apiVersion: wyrd/v1\nkind: Prompt\nmetadata:\n  name: spaced\n  version: 1.0.0\n  space: default\nspec:\n  provider: openai\n  model: gpt-4o\n  messages:\n    - role: user\n      content: hello\n",
        )
        .expect("spaced metadata writes");
        let spaced_ref = temp.path().join("spaced-ref.yaml");
        std::fs::write(
            &spaced_ref,
            "apiVersion: wyrd/v1\nkind: Agent\nmetadata:\n  name: spaced-agent\n  version: 1.0.0\nspec:\n  prompt:\n    kind: Prompt\n    name: cli-prompt\n    version: 1.0.0\n    space: default\n  execution_route:\n    kind: native\n",
        )
        .expect("spaced reference writes");
        for spaced in [&spaced_metadata, &spaced_ref] {
            let refused = run_cli_async!(
                "declare",
                "--check",
                spaced.to_str().expect("spaced path is UTF-8"),
                "--format",
                "json",
            );
            assert_eq!(refused.status.code(), Some(64));
            let error: Value =
                serde_json::from_slice(&refused.stderr).expect("stderr is one document");
            assert_eq!(error["code"], "WYRD_CLI_400_CARD_LOAD");
            assert!(
                error["details"]["diagnostics"][0]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("unknown field `space`")),
                "{error}"
            );
        }

        stop_cli_server(server, shutdown, serve_handle).await;
    }

    /// A Service account bound viewer at one Verifier family lists and reads
    /// only that family through the CLI; the other family's Card is the same
    /// not-found an absent Card is.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn a_family_bound_viewer_lists_only_that_family() {
        use wyrd_client::principals::{
            CreateServicePrincipalRequest, PermissionScope, Principals, ScopedRoleAssignment,
        };
        use wyrd_spec::auth::CardPermissionScope;
        use wyrd_spec::envelope::CardKind;
        use wyrd_spec::ids::CardName;

        let (server, base_url, _storage_root, shutdown, serve_handle) = start_cli_server().await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-scope-admin", &["admin"])
            .await
            .expect("admin bootstraps")
        else {
            panic!("admin bootstrap returned a non-user principal");
        };
        let cards = public_cards_client(&base_url, &jwt).await;
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/cards");
        for fixture in ["code-review.yaml", "unrelated.yaml"] {
            cards
                .declare_from_path(fixtures.join("repository_declaration").join(fixture))
                .await
                .unwrap_or_else(|error| panic!("{fixture} declares: {error}"));
        }
        let mut config = ClientConfig::default();
        config.http.base_url.clone_from(&base_url);
        let auth = AuthMiddleware::new(
            &config,
            ResolvedCredential::BearerToken(SecretString::from(jwt.clone())),
        )
        .expect("admin auth builds");
        let transport =
            HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
        let created =
            Principals::connect_with(&WyrdClient::from_parts(auth, transport, config.grpc))
                .await
                .expect("principals connect")
                .create_service_principal(&CreateServicePrincipalRequest {
                    name: "cli-payments-reader".to_owned(),
                    description: None,
                    assignments: vec![ScopedRoleAssignment {
                        role: "viewer".to_owned(),
                        scope: PermissionScope::Card(CardPermissionScope::family(
                            CardKind::Verifier,
                            CardName::new("code-review").expect("valid name"),
                        )),
                    }],
                    workload_restriction: None,
                })
                .await
                .expect("the scoped account is created");
        let token = server
            .exchange_api_key(&SecretString::from(created.credential.expose().to_owned()))
            .await
            .expect("the key exchanges");

        let list = run_cli_async_with_token!(
            &token, "list", "--kind", "Verifier", "--server", &base_url, "--format", "json",
        );
        assert!(
            list.status.success(),
            "{}",
            String::from_utf8_lossy(&list.stderr)
        );
        let listed: Value = serde_json::from_slice(&list.stdout).expect("list output is JSON");
        let names = listed["items"]
            .as_array()
            .expect("list items")
            .iter()
            .map(|item| item["name"].as_str().expect("item name"))
            .collect::<Vec<_>>();
        assert_eq!(names, ["code-review"], "{listed}");
        for (name, found) in [("code-review", true), ("unrelated-check", false)] {
            let read = run_cli_async_with_token!(
                &token, "latest", "--kind", "Verifier", "--name", name, "--server", &base_url,
                "--format", "json",
            );
            assert_eq!(
                read.status.success(),
                found,
                "{name}: {}",
                String::from_utf8_lossy(&read.stderr)
            );
            if !found {
                assert_eq!(
                    first_stderr_json(&read)["code"],
                    "WYRD_REGISTRY_404_CARD_NOT_FOUND"
                );
            }
        }

        stop_cli_server(server, shutdown, serve_handle).await;
    }

    /// An administrator grants, inspects and removes scoped access through
    /// `wyrd principal access`, and the account's Card reads follow it.
    ///
    /// A direct `viewer` grant on the `code-review` family lets the account
    /// read that family and nothing else; a custom role bound to a local
    /// group reaches `unrelated-check` only while the account is a member.
    /// `show` names each grant's binding, scope and source. Revoking the
    /// binding, deleting the group and its role end both reads. The
    /// account's own grant attempt is refused without creating a binding.
    ///
    /// # Panics
    /// Panics when a command succeeds, fails or prints contrary to the
    /// contract, or a read does not follow the access within propagation.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn administrators_manage_scoped_access_through_the_cli() {
        use wyrd_client::principals::Principals;

        let (server, base_url, _storage_root, shutdown, serve_handle) = start_cli_server().await;
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("cli-access-admin", &["admin"])
            .await
            .expect("admin bootstraps")
        else {
            panic!("admin bootstrap returned a non-user principal");
        };
        let cards = public_cards_client(&base_url, &jwt).await;
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/cards");
        for fixture in ["code-review.yaml", "unrelated.yaml"] {
            cards
                .declare_from_path(fixtures.join("repository_declaration").join(fixture))
                .await
                .unwrap_or_else(|error| panic!("{fixture} declares: {error}"));
        }
        let run = |token: &str, arguments: &[&str]| {
            let mut arguments: Vec<String> = arguments.iter().map(|&arg| arg.to_owned()).collect();
            arguments.extend(["--server".to_owned(), base_url.clone()]);
            run_cli_owned_with_token(arguments, Some(token.to_owned()))
        };
        let succeeded = |output: &Output| {
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(
                output.status.success(),
                "command failed: stdout={stdout} stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            stdout
        };
        let field = |stdout: &str, name: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .unwrap_or_else(|| panic!("{name} is printed: {stdout}"))
                .to_owned()
        };
        let created = succeeded(
            &run(
                &jwt,
                &[
                    "principal",
                    "credential",
                    "create-principal",
                    "--name",
                    "cli-access-target",
                ],
            )
            .await,
        );
        let target = field(&created, "principal_id: ");
        let token = server
            .exchange_api_key(&SecretString::from(field(&created, "credential: ")))
            .await
            .expect("the key exchanges");
        let reads = |name: &'static str| {
            let token = token.clone();
            let base_url = base_url.clone();
            async move {
                run_cli_owned_with_token(
                    [
                        "latest", "--kind", "Verifier", "--name", name, "--server", &base_url,
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                    Some(token),
                )
                .await
                .status
                .success()
            }
        };
        let show = || {
            run(
                &jwt,
                &["principal", "access", "show", "--principal", &target],
            )
        };
        let direct = ["--principal", target.as_str(), "--kind", "service"];
        let family = "viewer:Verifier/code-review";

        let refused = run(
            &token,
            &[
                &["principal", "access", "grant"][..],
                &direct,
                &["--grant", family],
            ]
            .concat(),
        )
        .await;
        assert!(!refused.status.success(), "the account cannot grant itself");
        assert_eq!(
            first_stderr_json(&refused)["code"],
            "WYRD_PERMISSION_403_DENIED_RBAC"
        );
        assert!(
            !succeeded(&show().await).contains("grant  "),
            "the refused grant created no binding"
        );
        assert!(!reads("code-review").await);

        let granted = succeeded(
            &run(
                &jwt,
                &[
                    &["principal", "access", "grant"][..],
                    &direct,
                    &["--grant", family],
                ]
                .concat(),
            )
            .await,
        );
        let binding = granted
            .split_whitespace()
            .next()
            .expect("grant prints its binding")
            .to_owned();
        assert_eq!(
            granted,
            format!("{binding}  {family}  service:{target}  direct\n")
        );
        assert!(
            succeeded(&show().await).contains(&format!("grant  {binding}  {family}  direct")),
            "show names the binding"
        );
        assert!(within_propagation(&true, || reads("code-review")).await);
        assert!(
            !reads("unrelated-check").await,
            "only the family is granted"
        );

        succeeded(
            &run(
                &jwt,
                &[
                    "principal",
                    "access",
                    "put-role",
                    "--role",
                    "cli_reader",
                    "--operation",
                    "cards:read",
                    "--description",
                    "Reads Cards",
                ],
            )
            .await,
        );
        let mut config = ClientConfig::default();
        config.http.base_url.clone_from(&base_url);
        let auth = AuthMiddleware::new(
            &config,
            ResolvedCredential::BearerToken(SecretString::from(jwt.clone())),
        )
        .expect("admin auth builds");
        let transport =
            HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
        let roles = Principals::connect_with(&WyrdClient::from_parts(auth, transport, config.grpc))
            .await
            .expect("principals connect")
            .roles(&wyrd_spec::auth::RoleQuery {
                name: Some("cli_reader".to_owned()),
                ..wyrd_spec::auth::RoleQuery::default()
            })
            .await
            .expect("roles read")
            .roles;
        assert_eq!(
            roles
                .iter()
                .find(|role| role.name == "cli_reader")
                .and_then(|role| role.description.as_deref()),
            Some("Reads Cards"),
            "the server keeps the summary the CLI sent"
        );
        let group = succeeded(
            &run(
                &jwt,
                &[
                    "principal",
                    "access",
                    "create-group",
                    "--name",
                    "cli-readers",
                ],
            )
            .await,
        );
        let group = group
            .split_whitespace()
            .next()
            .expect("group id")
            .to_owned();
        succeeded(
            &run(
                &jwt,
                &[
                    "principal",
                    "access",
                    "grant",
                    "--group",
                    &group,
                    "--grant",
                    "cli_reader:Verifier/unrelated-check",
                ],
            )
            .await,
        );
        let member = ["--group", group.as_str(), "--principal", target.as_str()];
        succeeded(
            &run(
                &jwt,
                &[&["principal", "access", "add-member"][..], &member].concat(),
            )
            .await,
        );
        assert!(
            succeeded(&show().await)
                .contains("cli_reader:Verifier/unrelated-check  group:cli-readers"),
            "show names the group source"
        );
        assert!(within_propagation(&true, || reads("unrelated-check")).await);
        succeeded(
            &run(
                &jwt,
                &[&["principal", "access", "remove-member"][..], &member].concat(),
            )
            .await,
        );
        assert!(!within_propagation(&false, || reads("unrelated-check")).await);

        assert_eq!(
            succeeded(
                &run(
                    &jwt,
                    &["principal", "access", "revoke", "--binding", &binding]
                )
                .await
            ),
            granted,
            "revoke prints the removed binding"
        );
        assert!(!within_propagation(&false, || reads("code-review")).await);
        assert!(!succeeded(&show().await).contains("grant  "));
        succeeded(
            &run(
                &jwt,
                &["principal", "access", "delete-group", "--group", &group],
            )
            .await,
        );
        succeeded(
            &run(
                &jwt,
                &["principal", "access", "delete-role", "--role", "cli_reader"],
            )
            .await,
        );
        assert!(
            !succeeded(&run(&jwt, &["principal", "access", "roles"]).await).contains("cli_reader"),
            "the custom role is gone"
        );

        stop_cli_server(server, shutdown, serve_handle).await;
    }
}
