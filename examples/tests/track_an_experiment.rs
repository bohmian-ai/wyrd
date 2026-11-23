//! The Track an experiment guide's Rust program, run as a reader runs it.
//!
//! The journey runs the built `track_an_experiment` binary from an empty
//! directory against a real server, then reads the Run it printed back.

use std::process::Command;
use std::time::{Duration, Instant};

use secrecy::{ExposeSecret, SecretString};
use wyrd_ai::WyrdClient;
use wyrd_ai::config::ClientConfig;
use wyrd_ai::experiments::{
    MetricHistoryQuery, ParameterValue, Recording, RunArtifactsQuery, RunId, RunStatus,
};
use wyrd_ai::transport::{GrpcConfig, HttpConfig};
use wyrd_testing::server::WyrdTestServer;

/// The program prints its finished Run; reading that Run back finds the two
/// parameters, the three loss samples in step order and the note.
///
/// # Panics
/// Panics when the server cannot start, the program fails, or the Run reads
/// back differently.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn track_an_experiment_records_a_run() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("test server starts");
    let dir = tempfile::tempdir().expect("reader directory creates");
    let config = tempfile::tempdir().expect("config directory creates");
    let server_url = server
        .base_url()
        .expect("bound server has a URL")
        .to_owned();
    let grpc_url = server.grpc_url().expect("bound server has a gRPC URL");
    let key = server
        .tenant_admin_key()
        .await
        .expect("administrator key issues")
        .expose_secret()
        .to_owned();
    let client = WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: server_url.clone(),
            ..HttpConfig::default()
        },
        grpc: GrpcConfig {
            endpoint: grpc_url.clone(),
            ..GrpcConfig::default()
        },
        credential: Some(SecretString::from(key.clone())),
        ..ClientConfig::default()
    })
    .expect("client builds");

    // The in-process server keeps serving while the binary runs.
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_track_an_experiment"))
            .current_dir(dir.path())
            .env("WYRD_CONFIG_HOME", config.path())
            .env("WYRD_SERVER_URL", &server_url)
            .env("WYRD_GRPC_URL", &grpc_url)
            .env("WYRD_API_KEY", &key)
            .env_remove("WYRD_ACCESS_TOKEN")
            .env_remove("WYRD_WORKLOAD_TOKEN")
            .env_remove("WYRD_TENANT")
            .output()
            .expect("the program starts")
    })
    .await
    .expect("the program task joins");
    assert!(
        output.status.success(),
        "the program fails: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8(output.stdout).expect("the program prints UTF-8");
    let run_id = printed
        .trim()
        .strip_prefix("finished: Run ")
        .unwrap_or_else(|| panic!("the program prints its finished Run: {printed}"));
    let run_id = RunId::from_string(run_id.to_owned());

    let experiments = client.experiments();
    let deadline = Instant::now() + Duration::from_secs(60);
    let record = loop {
        let record = experiments.get_run(&run_id).await.expect("the Run reads");
        if record.summary.recording == Recording::Complete {
            break record;
        }
        assert!(Instant::now() < deadline, "the Run never completes");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    assert_eq!(record.summary.status, RunStatus::Finished);
    assert_eq!(
        record.summary.experiment_ref.name.as_str(),
        "churn-training"
    );
    assert_eq!(
        record.summary.parameters.get("max_depth"),
        Some(&ParameterValue::Int(3))
    );
    assert_eq!(
        record.summary.parameters.get("learning_rate"),
        Some(&ParameterValue::Float(0.05))
    );
    let history = experiments
        .get_metric_history(&run_id, "loss", &MetricHistoryQuery::default())
        .await
        .expect("the loss history reads");
    let samples: Vec<_> = history
        .items
        .iter()
        .map(|point| (point.step, point.value))
        .collect();
    assert_eq!(samples, [(1, 0.52), (2, 0.41), (3, 0.33)]);
    let outputs = experiments
        .list_artifacts(&run_id, &RunArtifactsQuery::default())
        .await
        .expect("the outputs read");
    assert_eq!(
        outputs
            .items
            .iter()
            .map(|output| output.path.as_str())
            .collect::<Vec<_>>(),
        ["notes/summary.txt"]
    );
    server.shutdown().await.expect("test server shuts down");
}
