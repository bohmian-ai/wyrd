//! Real-server journey for the compiled `wyrd experiment` command.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use wyrd_client::WyrdClient;
use wyrd_client::config::ClientConfig;
use wyrd_client::experiments::{Experiments, RunId};
use wyrd_client::transport::{GrpcConfig, HttpConfig};
use wyrd_testing::WyrdTestServer;

use crate::principal_journey::run_cli_async_with_credential;

/// How long a read may take to show records the server accepted.
const VISIBLE: Duration = Duration::from_secs(60);

/// Write the request document `request` as `name` under `dir` and return
/// its path.
///
/// # Panics
/// Panics when the file cannot be written.
fn document(dir: &Path, name: &str, request: &Value) -> String {
    let path = dir.join(name);
    std::fs::write(&path, request.to_string()).expect("the request document is written");
    path.to_str().expect("a UTF-8 path").to_owned()
}

/// The JSON a successful command printed.
///
/// # Panics
/// Panics when the command failed or printed anything but one JSON document.
fn printed(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "the command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("the command prints JSON")
}

/// Assert a command was refused with the stable error `code`.
///
/// # Panics
/// Panics when the command succeeded or reported another error.
fn refused(output: &Output, code: &str) {
    assert!(!output.status.success(), "the command succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(code), "the CLI reports {code}: {stderr}");
}

/// An editor starts a trial, records a batch twice, ends the Run and reads
/// it back with the compiled CLI: the retried batch records once, changed
/// content under its retry identity is refused, an ended Run cannot be
/// resumed, a viewer can read but not record, ending again succeeds only
/// with the same status, and a ranked search pages the complete trials one
/// at a time.
///
/// # Panics
/// Panics when a command is refused or accepted other than as specified, or
/// the Run does not read back as recorded.
#[tokio::test(flavor = "multi_thread")]
async fn experiment_commands_record_and_read_a_trial() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let base = server.base_url().expect("bound").to_owned();
    let mut keys = Vec::new();
    for (name, role) in [
        ("cli-tracking-editor", "editor"),
        ("cli-tracking-viewer", "viewer"),
    ] {
        let principal = server
            .bootstrap_service(name, &[role])
            .await
            .expect("principal bootstraps");
        keys.push(
            principal
                .api_key()
                .expect("a service bootstraps with a machine key")
                .expose_secret()
                .to_owned(),
        );
    }
    let [editor, viewer] = keys.try_into().expect("two principals");
    let run = |mut arguments: Vec<String>, key: &str| {
        arguments.extend(["--server".to_owned(), base.clone()]);
        run_cli_async_with_credential(arguments, "WYRD_API_KEY", key.to_owned())
    };
    let command = |verb: &[&str]| -> Vec<String> {
        std::iter::once("experiment")
            .chain(verb.iter().copied())
            .map(str::to_owned)
            .collect()
    };
    let dir = tempfile::tempdir().expect("a directory is created");

    let start = document(
        dir.path(),
        "start.json",
        &json!({
            "idempotency_key": "01a1fc00-0000-7000-8000-00000000000a",
            "experiment": "ranking",
            "run_name": "from-the-cli",
        }),
    );
    let started = printed(&run(command(&["start", "--file", &start]), &editor).await);
    assert_eq!(started["status"], "running");
    let run_id = started["run_id"].as_str().expect("a Run id").to_owned();
    let resumed = printed(&run(command(&["resume", &run_id]), &editor).await);
    assert_eq!(resumed["run_id"], run_id.as_str());

    // The same batch twice is one batch; other content under its identity
    // is refused, and a viewer may not record at all.
    let mut batch = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-00000000000b",
        "parameters": [{"name": "max_depth", "value": {"type": "int", "value": 8}}],
        "metrics": [{
            "name": "auc",
            "value": 0.9,
            "step": 1,
            "timestamp": "2026-11-20T00:00:00Z",
        }],
    });
    let record = document(dir.path(), "record.json", &batch);
    for _ in 0..2 {
        let accepted =
            printed(&run(command(&["record", &run_id, "--file", &record]), &editor).await);
        assert_eq!(accepted["run_id"], run_id.as_str());
    }
    batch["metrics"][0]["value"] = json!(0.1);
    let changed = document(dir.path(), "changed.json", &batch);
    refused(
        &run(command(&["record", &run_id, "--file", &changed]), &editor).await,
        "WYRD_EXPERIMENT_409_REQUEST_CONFLICT",
    );
    refused(
        &run(command(&["record", &run_id, "--file", &changed]), &viewer).await,
        "WYRD_PERMISSION_403_DENIED_RBAC",
    );

    // Later scores and one hardware sample, apart from the user metrics.
    let later = document(
        dir.path(),
        "later.json",
        &json!({
            "idempotency_key": "01a1fc00-0000-7000-8000-00000000000e",
            "metrics": [
                {"name": "auc", "value": 0.92, "step": 2, "timestamp": "2026-11-20T00:01:00Z"},
                {"name": "auc", "value": 0.95, "step": 3, "timestamp": "2026-11-20T00:02:00Z"},
            ],
            "hardware": {"enabled": true, "measurements": ["cpu_percent"]},
            "hardware_measurements": [{
                "name": "cpu_percent",
                "value": 41.5,
                "observed_at": "2026-11-20T00:01:00Z",
            }],
        }),
    );
    printed(&run(command(&["record", &run_id, "--file", &later]), &editor).await);

    let end = document(
        dir.path(),
        "end.json",
        &json!({
            "idempotency_key": "01a1fc00-0000-7000-8000-00000000000c",
            "status": "finished",
        }),
    );
    let ended = printed(&run(command(&["end", &run_id, "--file", &end]), &editor).await);
    assert_eq!(ended["status"], "finished");
    refused(
        &run(command(&["resume", &run_id]), &editor).await,
        "WYRD_EXPERIMENT_409_RUN_CLOSED",
    );

    // The viewer reads the finished Run once its final status and records are visible.
    let deadline = tokio::time::Instant::now() + VISIBLE;
    let record = loop {
        let output = run(command(&["get", &run_id]), &viewer).await;
        if output.status.success() {
            let record = printed(&output);
            let auc_step = record["metrics"]
                .as_array()
                .and_then(|metrics| metrics.iter().find(|m| m["name"] == "auc"))
                .and_then(|m| m["step"].as_i64());
            if record["status"] == "finished"
                && record["parameters"]["max_depth"]["value"] == 8
                && record["hardware"]["enabled"] == true
                && auc_step == Some(3)
            {
                break record;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Run never read back finished with all records: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    assert_eq!(
        record["parameters"],
        json!({"max_depth": {"type": "int", "value": 8}})
    );

    let history = printed(
        &run(
            command(&["metrics", &run_id, "auc", "--limit", "5"]),
            &viewer,
        )
        .await,
    );
    let points = history["items"].as_array().expect("a page of points");
    let values: Vec<&Value> = points.iter().map(|point| &point["value"]).collect();
    assert_eq!(
        values,
        [&json!(0.9), &json!(0.92), &json!(0.95)],
        "the retried batch recorded once: {history}"
    );

    // A half-open observation window, newest step first.
    let window = printed(
        &run(
            command(&[
                "metrics",
                &run_id,
                "auc",
                "--observed-from",
                "2026-11-20T00:01:00Z",
                "--observed-before",
                "2026-11-20T00:02:00Z",
                "--order",
                "step",
                "--direction",
                "desc",
            ]),
            &viewer,
        )
        .await,
    );
    let steps: Vec<&Value> = window["items"]
        .as_array()
        .expect("a page of points")
        .iter()
        .map(|point| &point["step"])
        .collect();
    assert_eq!(steps, [&json!(2)], "{window}");
    let newest = printed(
        &run(
            command(&[
                "metrics",
                &run_id,
                "auc",
                "--order",
                "step",
                "--direction",
                "desc",
            ]),
            &viewer,
        )
        .await,
    );
    assert_eq!(newest["items"][0]["step"], 3, "{newest}");
    refused(
        &run(
            command(&["metrics", &run_id, "auc", "--order", "sideways"]),
            &viewer,
        )
        .await,
        "--order",
    );

    // The CLI prints what the shared Rust client reads.
    assert_eq!(
        record["hardware"],
        json!({"enabled": true, "measurements": ["cpu_percent"]})
    );
    let reader = Experiments::connect_with(
        &WyrdClient::with_config(ClientConfig {
            grpc: GrpcConfig {
                endpoint: server.grpc_url().expect("a gRPC URL"),
                ..GrpcConfig::default()
            },
            http: HttpConfig {
                base_url: base.clone(),
                ..HttpConfig::default()
            },
            credential: Some(viewer.clone().into()),
            ..ClientConfig::default()
        })
        .expect("a client is configured"),
    )
    .await
    .expect("the tracking client connects");
    let read = reader
        .get_run(&RunId::from_string(run_id.clone()))
        .await
        .expect("the Run reads over the shared client");
    assert_eq!(
        serde_json::to_value(&read).expect("a record serializes"),
        record
    );

    let query = document(
        dir.path(),
        "query.json",
        &json!({
            "experiment": "ranking",
            "statuses": ["finished"],
            "metrics": [{"name": "auc", "op": "gt", "value": 0.5}],
        }),
    );
    let found = printed(&run(command(&["list", "--file", &query]), &viewer).await);
    let runs = found["items"].as_array().expect("a page of Runs");
    assert_eq!(runs.len(), 1, "{found}");
    assert_eq!(runs[0]["run_id"], run_id.as_str());
    let everything = printed(&run(command(&["list"]), &viewer).await);
    assert_eq!(everything["items"].as_array().map(Vec::len), Some(1));
    let ended_at = record["ended_at"].as_str().expect("an end time");
    for (bounds, expected) in [
        (json!({"ended_from": ended_at}), 1),
        (json!({"ended_before": ended_at}), 0),
        (json!({"started_from": "2999-01-01T00:00:00Z"}), 0),
        (
            json!({"metric_observed_before": "2026-11-20T00:01:00Z",
                "metrics": [{"name": "auc", "op": "lt", "value": 0.91}]}),
            1,
        ),
        (
            json!({"metrics": [{"name": "auc", "op": "lt", "value": 0.91}]}),
            0,
        ),
    ] {
        let mut bounded = bounds.clone();
        bounded["experiment"] = json!("ranking");
        let query = document(dir.path(), "bounded.json", &bounded);
        let found = printed(&run(command(&["list", "--file", &query]), &viewer).await);
        assert_eq!(
            found["items"].as_array().map(Vec::len),
            Some(expected),
            "{bounds}: {found}"
        );
    }

    let outputs = printed(&run(command(&["artifacts", &run_id]), &viewer).await);
    assert_eq!(outputs["items"], json!([]));

    // Ending again with the status the Run has succeeds; another conflicts.
    let replayed = printed(&run(command(&["end", &run_id, "--file", &end]), &editor).await);
    assert_eq!(replayed["ended_at"], ended["ended_at"]);
    let failed = document(
        dir.path(),
        "failed.json",
        &json!({
            "idempotency_key": "01a1fc00-0000-7000-8000-00000000000d",
            "status": "failed",
        }),
    );
    refused(
        &run(command(&["end", &run_id, "--file", &failed]), &editor).await,
        "WYRD_EXPERIMENT_409_STATUS_CONFLICT",
    );

    // A weaker finished trial and a stronger one still running: ranked by
    // their latest score, only finished trials page when filtered to finished,
    // one Run a page.
    let mut trials = Vec::new();
    for (mark, auc, finish) in [('b', 0.6, true), ('c', 0.99, false)] {
        let key = |step: u8| format!("01a1fc00-0000-7000-8000-00000000{mark}{mark}0{step}");
        let start = document(
            dir.path(),
            "trial.json",
            &json!({"idempotency_key": key(1), "experiment": "ranking"}),
        );
        let started = printed(&run(command(&["start", "--file", &start]), &editor).await);
        let trial = started["run_id"].as_str().expect("a Run id").to_owned();
        let score = document(
            dir.path(),
            "score.json",
            &json!({
                "idempotency_key": key(2),
                "metrics": [{
                    "name": "auc",
                    "value": auc,
                    "step": 1,
                    "timestamp": "2026-11-20T00:00:00Z",
                }],
            }),
        );
        printed(&run(command(&["record", &trial, "--file", &score]), &editor).await);
        if finish {
            let end = document(
                dir.path(),
                "trial-end.json",
                &json!({"idempotency_key": key(3), "status": "finished"}),
            );
            printed(&run(command(&["end", &trial, "--file", &end]), &editor).await);
        }
        trials.push(trial);
    }
    let [runner_up, unfinished] = trials.try_into().expect("two trials");
    let ranked = |finished_only: bool, cursor: Option<&Value>| {
        let mut query = json!({
            "experiment": "ranking",
            "sort": {"by": "metric", "name": "auc", "direction": "desc"},
            "limit": 1,
        });
        if finished_only {
            query["statuses"] = json!(["finished"]);
        }
        if let Some(cursor) = cursor {
            query["cursor"] = cursor.clone();
        }
        command(&[
            "list",
            "--file",
            &document(dir.path(), "ranked.json", &query),
        ])
    };
    let deadline = tokio::time::Instant::now() + VISIBLE;
    let mut pages = Vec::new();
    while pages != [run_id.as_str(), runner_up.as_str()] {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the finished trials never ranked: {pages:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        pages.clear();
        let mut cursor = None;
        loop {
            let page = printed(&run(ranked(true, cursor.as_ref()), &viewer).await);
            let items = page["items"].as_array().expect("a page of Runs");
            assert!(items.len() <= 1, "{page}");
            pages.extend(
                items
                    .iter()
                    .filter_map(|run| run["run_id"].as_str().map(str::to_owned)),
            );
            cursor = page.get("next_cursor").cloned();
            if cursor.is_none() {
                break;
            }
        }
    }

    // Without the finished filter, the running trial ranks first once visible;
    // a cursor continues only the search that returned it.
    let deadline = tokio::time::Instant::now() + VISIBLE;
    let first = loop {
        let first = printed(&run(ranked(false, None), &viewer).await);
        if first["items"]
            .as_array()
            .and_then(|items| items.first())
            .and_then(|r| r["run_id"].as_str())
            == Some(unfinished.as_str())
        {
            break first;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the running trial never ranked first: {first}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    refused(
        &run(ranked(true, first.get("next_cursor")), &viewer).await,
        "WYRD_EXPERIMENT_422_INVALID_INPUT",
    );

    server.shutdown().await.expect("the server stops");
}
