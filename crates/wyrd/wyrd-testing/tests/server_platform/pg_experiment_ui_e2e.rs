//! Experiment workspace end-to-end journey host.
//!
//! Starts a real bound [`WyrdTestServer`] backed by real Postgres, Bifrost, and
//! object storage, seeds two isolated workspaces (`exp-alpha` and `exp-beta`)
//! through the real public Rust SDK ([`Cards`], [`Experiments`], [`WyrdClient`]),
//! flushes Bifrost so analytical reads are complete, and verifies multipage
//! Run and file reads, previews, native Bifrost tables, and authorization
//! boundaries directly against the server, then opens the same Runs in Chromium
//! through the shared launcher (`tests/experiment.integration.test.ts`).

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{ArrayRef, Float64Array, StringArray};
use arrow::record_batch::RecordBatch;
use base64::Engine as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_client::WyrdClient;
use wyrd_client::cards::{CardRef, Cards};
use wyrd_client::config::ClientConfig;
use wyrd_client::experiments::{
    EndRunRequest, ExperimentSelector, ExperimentSource, Experiments, Metric, Parameter,
    RecordRunRequest, RunId, RunRecord, RunStatus, StartRun, StartRunRequest,
};
use wyrd_client::transport::{GrpcConfig, HttpConfig};
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::metadata::Labels;
use wyrd_testing::{WyrdTestServer, WyrdTestServerBuilder};

use crate::identity_ui_e2e::{ActiveUiSuite, UiVitestRequest, free_port, run_ui_vitest};

/// Chromium cases of `tests/experiment.integration.test.ts`, all of which must pass.
const UI_CASES: &[&str] = &[
    "browse Runs, open one Run, compare selected Runs, every Run tab, and refresh live updates",
    "inspect plots, stored files and native tables of one Run",
    "bounded pages, search, reuse, direct links and late replies",
    "a person without access and another workspace learn nothing about a Run",
];

/// How long a read may wait for an accepted Run recording to become complete.
const VISIBLE: Duration = Duration::from_secs(60);

/// Number of filler Runs seeded to ensure total Runs exceed a 50-row page.
const FILLER_RUNS: usize = 50;

/// Models the running Run links: one more than a single read of judgments covers.
const LINKED_MODELS: usize = 21;

/// Points of the running Run's `sweep` metric: more than one page of a history.
const SWEEP_POINTS: i64 = 250;

/// Number of files uploaded in the batch directory to exceed a 50-file page.
const BATCH_FILE_COUNT: usize = 60;

/// Minimal valid 1x1 PNG pixel (base64).
const PIXEL_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/// Minimal valid 2x1 PNG image (hex) used as a second distinct plot.
const SECOND_PLOT_PNG_HEX: &str = "89504e470d0a1a0a0000000d49484452000000020000000108020000007b40e8dd0000000f49444154789c63e43a21c7c0c0000004aa00f2c8dcfebd0000000049454e44ae426082";

/// Minimal valid single-page PDF document for PDF preview and download tests.
const SAMPLE_PDF: &[u8] = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Count 1/Kids[3 0 R]>>endobj\n3 0 obj<</Type/Page/MediaBox[0 0 200 200]/Parent 2 0 R/Resources<<>>>>endobj\nxref\n0 4\n0000000000 65535 f \n0000000009 00000 n \n0000000052 00000 n \n0000000101 00000 n \ntrailer<</Size 4/Root 1 0 R>>\nstartxref\n178\n%%EOF\n";

/// HTML artifact containing an inline `<script>` probe to verify sandbox isolation.
const SANDBOX_HTML: &str = "<!doctype html>\n<html><head><title>Sandbox</title></head><body><h1>Sandbox Probe</h1><p>Isolated HTML content</p><script>window.__wyrdXssExecuted = true; document.title = 'PWNED';</script></body></html>\n";

/// Plain text artifact content for preview and raw download verification.
const README_TEXT: &str = "Experiment trial-alpha notes\nLine 2: verified real storage bytes\n";

/// Unsupported binary bytes for limitation display and byte-exact download.
const UNSUPPORTED_BINARY: &[u8] = &[0x00, 0x9f, 0x92, 0x96, 0xde, 0xad, 0xbe, 0xef];

/// Build an authenticated public [`WyrdClient`] pointed at `server`'s HTTP and
/// gRPC listeners using `api_key`.
///
/// # Panics
/// Panics when the server URLs are unavailable or client configuration fails.
fn sdk_client(server: &WyrdTestServer, api_key: &SecretString) -> WyrdClient {
    WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("bound server has gRPC URL"),
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: server
                .base_url()
                .expect("bound server has HTTP URL")
                .to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(api_key.clone()),
        ..ClientConfig::default()
    })
    .expect("SDK client builds")
}

/// Exchange an API key for a short-lived bearer access token against `server`.
///
/// # Panics
/// Panics when the token exchange request fails or returns no access token.
async fn access_token(server: &str, api_key: &str) -> String {
    let reply = reqwest::Client::new()
        .post(format!("{server}/auth/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", api_key),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
        .expect("token exchange sends");
    assert!(
        reply.status().is_success(),
        "token exchange failed: {}",
        reply.status()
    );
    let body: Value = reply.json().await.expect("token body decodes");
    body["access_token"]
        .as_str()
        .expect("access_token present")
        .to_owned()
}

/// Declare one Card from `yaml` through the public [`Cards`] SDK handle.
///
/// # Panics
/// Panics when writing the temporary file or declaring the Card fails.
async fn declare_card(cards: &Cards, filename: &str, yaml: &str) -> CardRef {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let path = dir.path().join(filename);
    std::fs::write(&path, yaml).expect("card yaml writes");
    cards
        .declare_from_path(&path)
        .await
        .unwrap_or_else(|error| panic!("card {filename} declares: {error:?}"))
        .root
}

/// Poll `experiments.get_run` until `run_id` is readable as finished.
///
/// # Panics
/// Panics when the Run does not become visible as finished within [`VISIBLE`].
async fn wait_complete(experiments: &Experiments, run_id: &RunId) -> RunRecord {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let record = experiments.get_run(run_id).await;
        if let Ok(record) = &record
            && record.summary.status == RunStatus::Finished
        {
            return record.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Run {run_id} never read finished: {record:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Build a predictions [`RecordBatch`] with `rows` rows (`row-0000` onward).
///
/// # Panics
/// Panics when constructing the Arrow record batch fails.
fn predictions_batch(prefix: &str, rows: usize) -> RecordBatch {
    let labels: ArrayRef = Arc::new(StringArray::from_iter_values(
        (0..rows).map(|index| format!("{prefix}-{index:04}")),
    ));
    let scores: ArrayRef =
        Arc::new(Float64Array::from_iter_values((0..rows).map(|index| {
            0.5 + 0.05 * f64::from(u32::try_from(index).unwrap_or(0))
        })));
    RecordBatch::try_from_iter([("label", labels), ("score", scores)])
        .expect("predictions batch builds")
}

/// Serialize a [`CardRef`] into a compact JSON fixture object.
fn card_json(card: &CardRef) -> Value {
    json!({
        "kind": card.kind,
        "name": card.name.as_str(),
        "version": card.version.to_string(),
        "uid": card.uid.as_ref().map(ToString::to_string),
    })
}

/// Execute one direct verification of `verifier_uid` against `subject_uid`
/// in tenant A (`exp-alpha`).
///
/// # Panics
/// Panics when the verification execution request is refused.
async fn execute_verification(
    server: &str,
    token: &str,
    verifier_uid: &str,
    subject_uid: &str,
    answer: i64,
) {
    let reply = reqwest::Client::new()
        .post(format!(
            "{server}/v1/tenants/exp-alpha/verification/execute"
        ))
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .json(&json!({
            "verifier_card_uid": verifier_uid,
            "card_uid": subject_uid,
            "inputs": { "answer": { "kind": "json", "value": answer } },
        }))
        .send()
        .await
        .expect("verification execute sends");
    assert!(
        reply.status().is_success(),
        "verification execute failed ({}): {}",
        reply.status(),
        reply.text().await.unwrap_or_default()
    );
}

/// Seed a fast finished Run with one metric value through the wire SDK methods.
///
/// # Panics
/// Panics when starting, recording, or ending the Run fails.
async fn seed_fast_run(
    experiments: &Experiments,
    experiment: &CardRef,
    run_name: &str,
    val_auc: f64,
    max_depth: i64,
) -> RunId {
    let started = experiments
        .start(&StartRunRequest {
            idempotency_key: Uuid::now_v7(),
            experiment: ExperimentSelector::Exact(experiment.clone()),
            run_name: Some(run_name.to_owned()),
            description: Some(format!("Seeded pagination trial {run_name}")),
            labels: Labels::new(),
            parent_run_id: None,
            source: None,
        })
        .await
        .unwrap_or_else(|error| panic!("fast run {run_name} starts: {error}"));
    let run_id = started.run_id;
    experiments
        .record(
            &run_id,
            &RecordRunRequest {
                idempotency_key: Uuid::now_v7(),
                metrics: vec![
                    Metric::new("val_auc", val_auc)
                        .and_then(|metric| metric.with_step(1))
                        .map(|metric| metric.with_timestamp(chrono::Utc::now()))
                        .expect("valid metric"),
                ],
                parameters: vec![Parameter::new("max_depth", max_depth).expect("valid param")],
                labels: Labels::new(),
                description: wyrd_spec::experiment::DescriptionChange::Keep,
                cards: Vec::new(),
                artifacts: Vec::new(),
                hardware: None,
                hardware_measurements: Vec::new(),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("fast run {run_name} records: {error}"));
    experiments
        .end(
            &run_id,
            &EndRunRequest {
                idempotency_key: Uuid::now_v7(),
                status: RunStatus::Finished,
            },
        )
        .await
        .unwrap_or_else(|error| panic!("fast run {run_name} ends: {error}"));
    run_id
}

/// Seed Tenant A (`exp-alpha`) with a full Experiment, registered Cards,
/// Verifier judgments, two primary trials, multipage Runs with tied sort values
/// and a search match beyond page 1, multipage files, native Bifrost tables
/// (populated and empty), an active running trial, and an unauthorized scoped
/// principal.
///
/// # Panics
/// Panics when any SDK or HTTP seeding step fails.
async fn seed_tenant_a(srv: &WyrdTestServer, server_url: &str) -> (DataTenantId, Value) {
    let tenant = srv.seed_tenant("exp-alpha").await.expect("tenant A seeds");
    let admin_key = srv
        .bootstrap_service_in_tenant(tenant, "exp-alpha-admin", &["admin"])
        .await
        .expect("tenant A admin bootstraps")
        .api_key()
        .expect("admin has API key")
        .clone();
    let denied_key = srv
        .bootstrap_service_in_tenant(tenant, "exp-alpha-denied", &[])
        .await
        .expect("tenant A bare principal bootstraps")
        .api_key()
        .expect("bare principal has API key")
        .clone();

    let client = sdk_client(srv, &admin_key);
    let cards = Cards::connect_with(&client).await.expect("cards connect");
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("experiments connect");

    let experiment_ref = declare_card(
        &cards,
        "experiment.yaml",
        "apiVersion: wyrd/v1\nkind: Experiment\nmetadata:\n  name: churn-forecast\n  version: \"1.0.0\"\nspec:\n  default_parameters:\n    learning_rate:\n      type: float\n      value: 0.025\n",
    )
    .await;
    let data_ref = declare_card(
        &cards,
        "data.yaml",
        "apiVersion: wyrd/v1\nkind: Data\nmetadata:\n  name: churn-dataset\n  version: \"1.0.0\"\nspec:\n  interface:\n    kind: Parquet\n    meta:\n      compression: Snappy\n  schema:\n    columns:\n      - name: tenure_months\n        dtype: int32\n  stats:\n    row_count: 1000\n    col_count: 1\n    byte_count: 4096\n    sha256: \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
    )
    .await;
    let model_v1_ref = declare_card(
        &cards,
        "model-v1.yaml",
        "apiVersion: wyrd/v1\nkind: Model\nmetadata:\n  name: churn-model\n  version: \"1.0.0\"\nspec:\n  interface:\n    kind: Custom\n    meta:\n      framework_version: \"0.1.0\"\n      loader_module: fixture\n      loader_class: ChurnModel\n      extra: {}\n  task_type: Other\n  signature:\n    inputs:\n      - name: f0\n        dtype: float64\n    outputs:\n      - name: score\n        dtype: float64\n  card_refs: []\n",
    )
    .await;
    let model_v2_ref = declare_card(
        &cards,
        "model-v2.yaml",
        "apiVersion: wyrd/v1\nkind: Model\nmetadata:\n  name: churn-model\n  version: \"2.0.0\"\nspec:\n  interface:\n    kind: Custom\n    meta:\n      framework_version: \"0.2.0\"\n      loader_module: fixture\n      loader_class: ChurnModelV2\n      extra: {}\n  task_type: Other\n  signature:\n    inputs:\n      - name: f0\n        dtype: float64\n    outputs:\n      - name: score\n        dtype: float64\n  card_refs: []\n",
    )
    .await;
    let verifier_ref = declare_card(
        &cards,
        "verifier.yaml",
        "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: accuracy-gate\n  version: \"1.0.0\"\nspec:\n  inputs:\n    answer:\n      type: json\n  requirements:\n    - id: meets-threshold\n      statement: \"Model meets accuracy threshold\"\n      check:\n        kind: assert\n        path: inputs.answer\n        operator: equals\n        expected: 1\n",
    )
    .await;

    let token = access_token(server_url, admin_key.expose_secret()).await;
    let verifier_uid = verifier_ref.uid.as_ref().expect("verifier uid").to_string();
    let model_v1_uid = model_v1_ref.uid.as_ref().expect("model v1 uid").to_string();
    let model_v2_uid = model_v2_ref.uid.as_ref().expect("model v2 uid").to_string();

    // Seed the search/filter match beyond page 1 FIRST so newest-first ordering places it on page 2.
    let needle_id = seed_fast_run(
        &experiments,
        &experiment_ref,
        "needle-beyond-page-one",
        0.77,
        6,
    )
    .await;

    // Seed two runs with tied val_auc sort values plus filler runs to exceed page 1 (50 rows).
    let tie_a_id = seed_fast_run(&experiments, &experiment_ref, "tie-run-a", 0.88, 5).await;
    let tie_b_id = seed_fast_run(&experiments, &experiment_ref, "tie-run-b", 0.88, 5).await;
    for index in 0..FILLER_RUNS {
        let name = format!("filler-{index:03}");
        let score = 0.50 + 0.004 * f64::from(u32::try_from(index).unwrap_or(0));
        seed_fast_run(&experiments, &experiment_ref, &name, score, 3).await;
    }

    // Primary Trial 2 (trial-beta): comparison trial with distinct params/metrics and hardware disabled.
    let beta = experiments
        .start_run(
            StartRun::exact(experiment_ref.clone())
                .run_name("trial-beta")
                .description("Comparison trial without hardware sampling")
                .label("stage", "baseline")
                .source(ExperimentSource {
                    repository: None,
                    commit: None,
                    uri: Some("https://ci.example.test/jobs/102".to_owned()),
                    dirty: Some(true),
                })
                .record_hardware(false)
                .build()
                .expect("trial-beta start valid"),
        )
        .await
        .expect("trial-beta starts");
    let beta_id = beta.run_id().clone();
    beta.log_parameters(&[
        Parameter::new("learning_rate", 0.05_f64).expect("float param"),
        Parameter::new("max_depth", 4_i64).expect("int param"),
        Parameter::new("optimizer", "sgd").expect("string param"),
        Parameter::new("early_stopping", false).expect("bool param"),
        Parameter::new("schedule", json!({"warmup": 0, "decay": "step"})).expect("json param"),
    ])
    .expect("trial-beta params queue");
    for (step, auc, loss) in [
        (1, 0.68, 0.70),
        (2, 0.74, 0.58),
        (3, 0.79, 0.49),
        (4, 0.83, 0.44),
    ] {
        beta.log_metric(
            Metric::new("val_auc", auc)
                .and_then(|metric| metric.with_step(step))
                .expect("valid auc"),
        )
        .expect("beta auc queues");
        beta.log_metric(
            Metric::new("val_loss", loss)
                .and_then(|metric| metric.with_step(step))
                .expect("valid loss"),
        )
        .expect("beta loss queues");
    }
    beta.log_data(data_ref.clone())
        .await
        .expect("beta logs data card");
    beta.log_card(model_v2_ref.clone())
        .await
        .expect("beta logs model v2");
    beta.end(RunStatus::Finished)
        .await
        .expect("trial-beta ends");

    // Primary Trial 1 (trial-alpha): full typed params, multi-step metrics, hardware enabled,
    // registered Cards, all viewer file types + multipage batch directory, populated + empty native tables.
    let alpha = experiments
        .start_run(
            StartRun::exact(experiment_ref.clone())
                .run_name("trial-alpha")
                .description("Primary trial with full artifacts, tables, and hardware")
                .label("stage", "candidate")
                .source(ExperimentSource {
                    repository: None,
                    commit: None,
                    uri: Some("https://ci.example.test/jobs/101".to_owned()),
                    dirty: Some(false),
                })
                .record_hardware(true)
                .build()
                .expect("trial-alpha start valid"),
        )
        .await
        .expect("trial-alpha starts");
    let alpha_id = alpha.run_id().clone();
    alpha
        .log_parameters(&[
            Parameter::new("learning_rate", 0.025_f64).expect("float param"),
            Parameter::new("max_depth", 8_i64).expect("int param"),
            Parameter::new("optimizer", "adamw").expect("string param"),
            Parameter::new("early_stopping", true).expect("bool param"),
            Parameter::new("schedule", json!({"warmup": 10, "decay": "cosine"}))
                .expect("json param"),
        ])
        .expect("trial-alpha params queue");
    for (step, auc, loss) in [
        (1, 0.72, 0.61),
        (2, 0.79, 0.48),
        (3, 0.85, 0.39),
        (4, 0.89, 0.31),
        (5, 0.92, 0.27),
    ] {
        alpha
            .log_metric(
                Metric::new("val_auc", auc)
                    .and_then(|metric| metric.with_step(step))
                    .expect("valid auc"),
            )
            .expect("alpha auc queues");
        alpha
            .log_metric(
                Metric::new("val_loss", loss)
                    .and_then(|metric| metric.with_step(step))
                    .expect("valid loss"),
            )
            .expect("alpha loss queues");
    }
    alpha
        .log_metric(
            Metric::new("false_alarms", 0.0)
                .and_then(|metric| metric.with_step(5))
                .expect("valid false alarms"),
        )
        .expect("alpha false alarms queue");
    alpha
        .log_data(data_ref.clone())
        .await
        .expect("alpha logs data card");
    alpha
        .log_card(model_v1_ref.clone())
        .await
        .expect("alpha logs model v1");

    // Upload real files across every supported viewer + sandboxed HTML + unsupported binary + multipage dir.
    let pixel_png = base64::engine::general_purpose::STANDARD
        .decode(PIXEL_PNG_B64)
        .expect("pixel png decodes");
    let second_png = hex::decode(SECOND_PLOT_PNG_HEX).expect("second png decodes");
    alpha
        .log_plot(&pixel_png, "plots/roc-curve.png")
        .await
        .expect("roc plot uploads");
    alpha
        .log_plot(&second_png, "plots/loss-curve.png")
        .await
        .expect("loss plot uploads");
    alpha
        .log_text(README_TEXT, "notes/readme.txt")
        .await
        .expect("readme uploads");
    alpha
        .log_json(
            &json!({"model": "churn-model", "version": "1.0.0", "layers": [64, 32, 1]}),
            "config/hparams.json",
        )
        .await
        .expect("hparams json uploads");

    let staging = tempfile::tempdir().expect("staging dir creates");
    let pdf_path = staging.path().join("summary.pdf");
    std::fs::write(&pdf_path, SAMPLE_PDF).expect("pdf writes");
    alpha
        .log_artifact(pdf_path.as_path(), Some("reports/summary.pdf"))
        .await
        .expect("pdf uploads");

    let csv_path = staging.path().join("metrics.csv");
    let mut csv_bytes = b"step,val_auc,val_loss\n".to_vec();
    for step in 1..=12 {
        csv_bytes.extend_from_slice(
            format!(
                "{step},{:.3},{:.3}\n",
                0.70 + 0.015 * f64::from(step),
                0.65 - 0.03 * f64::from(step)
            )
            .as_bytes(),
        );
    }
    std::fs::write(&csv_path, &csv_bytes).expect("csv writes");
    alpha
        .log_artifact(csv_path.as_path(), Some("tables/metrics.csv"))
        .await
        .expect("csv uploads");

    let html_path = staging.path().join("sandbox.html");
    std::fs::write(&html_path, SANDBOX_HTML).expect("html writes");
    alpha
        .log_artifact(html_path.as_path(), Some("reports/sandbox.html"))
        .await
        .expect("html uploads");

    let bin_path = staging.path().join("model.bin");
    std::fs::write(&bin_path, UNSUPPORTED_BINARY).expect("binary writes");
    alpha
        .log_artifact(bin_path.as_path(), Some("weights/model.bin"))
        .await
        .expect("binary uploads");

    // Multipage directory of 60 files so artifact listing genuinely spans multiple pages.
    let batch_dir = staging.path().join("z-batch");
    std::fs::create_dir_all(&batch_dir).expect("batch dir creates");
    for index in 1..=BATCH_FILE_COUNT {
        std::fs::write(
            batch_dir.join(format!("item-{index:03}.txt")),
            format!("batch item {index:03}\n"),
        )
        .expect("batch file writes");
    }
    alpha
        .log_artifact(batch_dir.as_path(), Some("z-batch"))
        .await
        .expect("batch directory uploads");

    // Native Bifrost output tables: one populated and one empty.
    let populated_output = alpha
        .log_table("predictions", &predictions_batch("alpha", 6), None)
        .await
        .expect("populated native table logs");
    let empty_output = alpha
        .log_table("empty_audit", &predictions_batch("empty", 0), None)
        .await
        .expect("empty native table logs");
    // One path that first held a table and now holds a file.
    alpha
        .log_table("replaced", &predictions_batch("stale", 2), None)
        .await
        .expect("replaced table logs");
    alpha
        .log_text("now a file\n", "replaced")
        .await
        .expect("replacing file uploads");

    // Allow the hardware sampler's initial tick to fire before ending with its final sample.
    tokio::time::sleep(Duration::from_millis(1150)).await;
    alpha
        .end(RunStatus::Finished)
        .await
        .expect("trial-alpha ends");

    // Active (running) Run that stays open so the Playwright test can push a live metric update.
    let live_started = experiments
        .start(&StartRunRequest {
            idempotency_key: Uuid::now_v7(),
            experiment: ExperimentSelector::Exact(experiment_ref.clone()),
            run_name: Some("trial-live".to_owned()),
            description: Some("Active running trial for live refresh verification".to_owned()),
            labels: Labels::new(),
            parent_run_id: None,
            source: None,
        })
        .await
        .expect("trial-live starts");
    let live_id = live_started.run_id;
    let mut swept_models = Vec::with_capacity(LINKED_MODELS);
    for index in 0..LINKED_MODELS {
        let yaml = format!(
            "apiVersion: wyrd/v1\nkind: Model\nmetadata:\n  name: swept-model-{index:02}\n  version: \"1.0.0\"\nspec:\n  interface:\n    kind: Custom\n    meta:\n      framework_version: \"0.1.0\"\n      loader_module: fixture\n      loader_class: SweptModel\n      extra: {{}}\n  task_type: Other\n  signature:\n    inputs:\n      - name: f0\n        dtype: float64\n    outputs:\n      - name: score\n        dtype: float64\n  card_refs: []\n",
        );
        swept_models.push(declare_card(&cards, "swept-model.yaml", &yaml).await);
    }
    let sweep = (1..=SWEEP_POINTS).map(|step| {
        Metric::new("sweep", 0.5)
            .and_then(|metric| metric.with_step(step))
            .map(|metric| metric.with_timestamp(chrono::Utc::now()))
            .expect("valid sweep point")
    });
    experiments
        .record(
            &live_id,
            &RecordRunRequest {
                idempotency_key: Uuid::now_v7(),
                metrics: vec![
                    Metric::new("val_auc", 0.75)
                        .and_then(|metric| metric.with_step(1))
                        .map(|metric| metric.with_timestamp(chrono::Utc::now()))
                        .expect("valid step 1"),
                    Metric::new("val_auc", 0.80)
                        .and_then(|metric| metric.with_step(2))
                        .map(|metric| metric.with_timestamp(chrono::Utc::now()))
                        .expect("valid step 2"),
                ]
                .into_iter()
                .chain(sweep)
                .collect(),
                parameters: vec![Parameter::new("learning_rate", 0.01_f64).expect("valid param")],
                labels: Labels::new(),
                description: wyrd_spec::experiment::DescriptionChange::Keep,
                cards: swept_models,
                artifacts: Vec::new(),
                hardware: None,
                hardware_measurements: Vec::new(),
            },
        )
        .await
        .expect("trial-live records initial metrics");

    // Record exact Model-version verification judgments AFTER the trials started (PASS for v1, FAIL for v2).
    execute_verification(server_url, &token, &verifier_uid, &model_v1_uid, 1).await;
    execute_verification(server_url, &token, &verifier_uid, &model_v2_uid, 2).await;

    wait_complete(&experiments, &alpha_id).await;
    wait_complete(&experiments, &beta_id).await;
    wait_complete(&experiments, &needle_id).await;

    let total_runs = FILLER_RUNS + 6;
    let fixture = json!({
        "key": "exp-alpha",
        "adminKey": admin_key.expose_secret(),
        "deniedKey": denied_key.expose_secret(),
        "experiment": card_json(&experiment_ref),
        "data": card_json(&data_ref),
        "modelV1": card_json(&model_v1_ref),
        "modelV2": card_json(&model_v2_ref),
        "verifier": card_json(&verifier_ref),
        "trialAlpha": {
            "runId": alpha_id.to_string(),
            "runName": "trial-alpha",
            "uri": "https://ci.example.test/jobs/101",
            "populatedTable": populated_output.table_name,
            "emptyTable": empty_output.table_name,
            "files": {
                "plotPng": "plots/roc-curve.png",
                "plotSecondPng": "plots/loss-curve.png",
                "pdf": "reports/summary.pdf",
                "csv": "tables/metrics.csv",
                "json": "config/hparams.json",
                "text": "notes/readme.txt",
                "html": "reports/sandbox.html",
                "binary": "weights/model.bin",
                "replacedTable": "replaced",
                "textContent": README_TEXT,
                "binaryHex": hex::encode(UNSUPPORTED_BINARY),
                "batchCount": BATCH_FILE_COUNT,
            },
        },
        "trialBeta": {
            "runId": beta_id.to_string(),
            "runName": "trial-beta",
            "uri": "https://ci.example.test/jobs/102",
        },
        "trialLive": {
            "runId": live_id.to_string(),
            "runName": "trial-live",
        },
        "tiedRuns": [
            { "runId": tie_a_id.to_string(), "runName": "tie-run-a", "valAuc": 0.88 },
            { "runId": tie_b_id.to_string(), "runName": "tie-run-b", "valAuc": 0.88 },
        ],
        "needleRun": {
            "runId": needle_id.to_string(),
            "runName": "needle-beyond-page-one",
        },
        "totalRuns": total_runs,
    });
    (tenant, fixture)
}

/// Seed Tenant B (`exp-beta`) with its own Experiment, Run, file, and native
/// Bifrost output table for strict cross-tenant isolation verification.
///
/// # Panics
/// Panics when any SDK seeding step fails.
async fn seed_tenant_b(srv: &WyrdTestServer) -> (DataTenantId, Value) {
    let tenant = srv.seed_tenant("exp-beta").await.expect("tenant B seeds");
    let admin_key = srv
        .bootstrap_service_in_tenant(tenant, "exp-beta-admin", &["admin"])
        .await
        .expect("tenant B admin bootstraps")
        .api_key()
        .expect("tenant B admin has API key")
        .clone();

    let client = sdk_client(srv, &admin_key);
    let cards = Cards::connect_with(&client).await.expect("cards connect");
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("experiments connect");

    let experiment_ref = declare_card(
        &cards,
        "beta-experiment.yaml",
        "apiVersion: wyrd/v1\nkind: Experiment\nmetadata:\n  name: secret-beta-exp\n  version: \"1.0.0\"\nspec:\n  default_parameters: {}\n",
    )
    .await;

    let run = experiments
        .start_run(
            StartRun::exact(experiment_ref.clone())
                .run_name("beta-secret-run")
                .description("Tenant B isolated trial")
                .build()
                .expect("beta run start valid"),
        )
        .await
        .expect("beta run starts");
    let run_id = run.run_id().clone();
    run.log_parameter(Parameter::new("secret_param", "tenant-b-only").expect("valid param"))
        .expect("beta param queues");
    run.log_metric(
        Metric::new("val_auc", 0.99)
            .and_then(|metric| metric.with_step(1))
            .expect("valid metric"),
    )
    .expect("beta metric queues");
    run.log_text("TENANT_B_CONFIDENTIAL_BYTES\n", "secrets/beta-note.txt")
        .await
        .expect("beta text uploads");
    let beta_table = run
        .log_table(
            "beta_predictions",
            &predictions_batch("beta-secret", 3),
            None,
        )
        .await
        .expect("beta table logs");
    run.end(RunStatus::Finished).await.expect("beta run ends");
    wait_complete(&experiments, &run_id).await;

    let fixture = json!({
        "key": "exp-beta",
        "adminKey": admin_key.expose_secret(),
        "experiment": card_json(&experiment_ref),
        "runId": run_id.to_string(),
        "runName": "beta-secret-run",
        "filePath": "secrets/beta-note.txt",
        "tableName": beta_table.table_name,
    });
    (tenant, fixture)
}

/// Runs recorded through the SDK, read over HTTP and then in Chromium: paged
/// Runs and files, previews, native Bifrost tables, comparison, refusals and
/// tenant isolation.
///
/// # Panics
/// Panics when server setup, SDK seeding, an authorization or read assertion,
/// or a browser case fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "exercises full SDK-seeded experiment workspace against Postgres and Bifrost"]
async fn experiment_ui_journey() {
    // A browser session is accepted only at the server's own public origin.
    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let grpc_addr = std::net::SocketAddr::from(([127, 0, 0, 1], free_port()));
    let origin = format!("http://{http_addr}");
    let srv = WyrdTestServerBuilder::default()
        .with_bind_addrs_for_test(http_addr, grpc_addr)
        .with_public_url_for_test(&origin)
        .start_bound()
        .await
        .expect("server starts");
    let server = srv.base_url().expect("bound server has a URL").to_owned();

    let (_tenant_a, fixture_a) = seed_tenant_a(&srv, &server).await;
    let (_tenant_b, fixture_b) = seed_tenant_b(&srv).await;
    srv.flush_bifrost().await.expect("seeded records flush");

    let admin_a_token = access_token(
        &server,
        fixture_a["adminKey"].as_str().expect("tenant A adminKey"),
    )
    .await;
    let denied_a_token = access_token(
        &server,
        fixture_a["deniedKey"].as_str().expect("tenant A deniedKey"),
    )
    .await;
    let admin_b_token = access_token(
        &server,
        fixture_b["adminKey"].as_str().expect("tenant B adminKey"),
    )
    .await;
    let exp_name = fixture_a["experiment"]["name"]
        .as_str()
        .expect("experiment name");
    let alpha_run_id = fixture_a["trialAlpha"]["runId"]
        .as_str()
        .expect("alpha runId");
    let beta_run_id = fixture_b["runId"].as_str().expect("beta runId");
    let populated_table = fixture_a["trialAlpha"]["populatedTable"]
        .as_str()
        .expect("populatedTable");
    let empty_table = fixture_a["trialAlpha"]["emptyTable"]
        .as_str()
        .expect("emptyTable");
    let beta_table = fixture_b["tableName"].as_str().expect("beta tableName");
    let total_runs =
        usize::try_from(fixture_a["totalRuns"].as_u64().expect("totalRuns")).expect("usize");

    let http = reqwest::Client::new();

    // 1. Multipage Run search (>50 seeded Runs) returns 50 + disjoint continuation with unique Run IDs.
    let query1 = wyrd_spec::experiment::RunQuery {
        experiment: Some(wyrd_spec::experiment::ExperimentSelector::Name(
            exp_name.parse().expect("experiment CardName"),
        )),
        limit: Some(50),
        ..wyrd_spec::experiment::RunQuery::default()
    };
    let page1_resp = http
        .post(format!(
            "{server}/v1/tenants/exp-alpha/experiments/runs/search"
        ))
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .json(&query1)
        .send()
        .await
        .expect("runs page 1");
    assert_eq!(page1_resp.status(), reqwest::StatusCode::OK);
    let page1: Value = page1_resp.json().await.expect("runs page 1 json");
    let p1_runs = page1["items"].as_array().expect("items array");
    assert_eq!(p1_runs.len(), 50);
    let p1_ids: std::collections::BTreeSet<String> = p1_runs
        .iter()
        .map(|row| row["run_id"].as_str().expect("run_id").to_owned())
        .collect();
    assert_eq!(p1_ids.len(), 50, "page 1 Run IDs must be unique");
    let next_cursor = page1["next_cursor"]
        .as_str()
        .expect("runs page 1 has next_cursor");
    let query2 = wyrd_spec::experiment::RunQuery {
        cursor: Some(next_cursor.to_owned()),
        ..query1
    };
    let page2_resp = http
        .post(format!(
            "{server}/v1/tenants/exp-alpha/experiments/runs/search"
        ))
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .json(&query2)
        .send()
        .await
        .expect("runs page 2");
    assert_eq!(page2_resp.status(), reqwest::StatusCode::OK);
    let page2: Value = page2_resp.json().await.expect("runs page 2 json");
    let p2_runs = page2["items"].as_array().expect("runs page 2 array");
    let p2_ids: std::collections::BTreeSet<String> = p2_runs
        .iter()
        .map(|row| row["run_id"].as_str().expect("run_id").to_owned())
        .collect();
    assert_eq!(p2_ids.len(), p2_runs.len(), "page 2 Run IDs must be unique");
    assert!(
        p1_ids.is_disjoint(&p2_ids),
        "Run pages 1 and 2 must be disjoint"
    );
    let all_run_ids: std::collections::BTreeSet<&str> = p1_ids
        .iter()
        .chain(p2_ids.iter())
        .map(String::as_str)
        .collect();
    assert_eq!(all_run_ids.len(), total_runs);
    assert!(
        all_run_ids.contains(alpha_run_id),
        "union includes trial-alpha"
    );

    // 2. Multipage Run files (>50 seeded files) returns 50 + disjoint path-ordered continuation.
    let files1_resp = http
        .get(format!(
            "{server}/v1/tenants/exp-alpha/experiments/runs/{alpha_run_id}/files?limit=50"
        ))
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .send()
        .await
        .expect("files page 1");
    assert_eq!(files1_resp.status(), reqwest::StatusCode::OK);
    let files1: Value = files1_resp.json().await.expect("files page 1 json");
    let f1 = files1["items"].as_array().expect("files items array");
    assert_eq!(f1.len(), 50);
    let f1_paths: std::collections::BTreeSet<String> = f1
        .iter()
        .map(|row| {
            row["relative_path"]
                .as_str()
                .expect("relative_path")
                .to_owned()
        })
        .collect();
    assert_eq!(f1_paths.len(), 50, "page 1 file paths must be unique");
    let files_cursor = files1["next_cursor"]
        .as_str()
        .expect("files page 1 has next_cursor");
    let files2_resp = http
        .get(format!(
            "{server}/v1/tenants/exp-alpha/experiments/runs/{alpha_run_id}/files"
        ))
        .query(&[("limit", "50"), ("cursor", files_cursor)])
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .send()
        .await
        .expect("files page 2");
    assert_eq!(files2_resp.status(), reqwest::StatusCode::OK);
    let files2: Value = files2_resp.json().await.expect("files page 2 json");
    let f2 = files2["items"].as_array().expect("files page 2");
    let f2_paths: std::collections::BTreeSet<String> = f2
        .iter()
        .map(|row| {
            row["relative_path"]
                .as_str()
                .expect("relative_path")
                .to_owned()
        })
        .collect();
    assert!(
        !f2_paths.is_empty(),
        "second page of files must be non-empty"
    );
    assert_eq!(f2_paths.len(), f2.len(), "page 2 file paths must be unique");
    assert!(
        f1_paths.is_disjoint(&f2_paths),
        "file pages 1 and 2 must be disjoint"
    );

    // 3. Run detail, actual file preview + byte-exact download, and native Bifrost tables.
    let detail_resp = http
        .get(format!(
            "{server}/v1/tenants/exp-alpha/experiments/runs/{alpha_run_id}"
        ))
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .send()
        .await
        .expect("run detail");
    assert_eq!(detail_resp.status(), reqwest::StatusCode::OK);
    let detail: Value = detail_resp.json().await.expect("run detail json");
    assert_eq!(detail["run_name"], "trial-alpha");
    let (alpha_artifact_uid, alpha_rel_path) = f1
        .iter()
        .chain(f2.iter())
        .find(|row| row["path"] == "notes/readme.txt")
        .map(|row| {
            (
                row["artifact"]["uid"]
                    .as_str()
                    .expect("notes/readme.txt artifact.uid")
                    .to_owned(),
                row["relative_path"]
                    .as_str()
                    .expect("notes/readme.txt relative_path")
                    .to_owned(),
            )
        })
        .expect("notes/readme.txt file row");
    let (binary_artifact_uid, binary_rel_path) = f1
        .iter()
        .chain(f2.iter())
        .find(|row| row["path"] == "weights/model.bin")
        .map(|row| {
            (
                row["artifact"]["uid"]
                    .as_str()
                    .expect("weights/model.bin artifact.uid")
                    .to_owned(),
                row["relative_path"]
                    .as_str()
                    .expect("weights/model.bin relative_path")
                    .to_owned(),
            )
        })
        .expect("weights/model.bin file row");

    // Text preview deserializes cleanly with exact uploaded text and zero limitations.
    let preview_resp = http
        .post(format!("{server}/v1/tenants/exp-alpha/cards/preview"))
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .json(&json!({
            "card_uid": alpha_artifact_uid,
            "relative_path": alpha_rel_path,
            "selection": { "text": {} },
        }))
        .send()
        .await
        .expect("readme preview");
    assert_eq!(preview_resp.status(), reqwest::StatusCode::OK);
    let preview: wyrd_spec::registry::CardFilePreview =
        preview_resp.json().await.expect("CardFilePreview json");
    assert!(
        preview.limitations.is_empty(),
        "readme text preview must have zero limitations: {preview:?}"
    );
    match preview.content {
        Some(wyrd_spec::registry::OpenedContent::Text(opened)) => {
            let rendered = opened
                .units
                .iter()
                .map(|u| u.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                rendered.trim_end_matches('\n'),
                README_TEXT.trim_end_matches('\n'),
                "readme text preview must match exact seeded bytes"
            );
        }
        other => panic!("expected OpenedContent::Text for readme, got {other:?}"),
    }

    // Binary download returns exact uploaded bytes with nosniff.
    let dl_init = http
        .post(format!("{server}/v1/tenants/exp-alpha/cards/download/init"))
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .json(&json!({
            "card_uid": binary_artifact_uid,
            "relative_path": binary_rel_path,
        }))
        .send()
        .await
        .expect("binary download init");
    assert_eq!(dl_init.status(), reqwest::StatusCode::OK);
    let dl_json: Value = dl_init.json().await.expect("download init json");
    let dl_url = dl_json["plan"]["get_url"]
        .as_str()
        .expect("download plan.get_url");
    let full_dl_url = if dl_url.starts_with("http") {
        dl_url.to_owned()
    } else {
        format!("{server}{dl_url}")
    };
    let dl_bytes_resp = http
        .get(&full_dl_url)
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .send()
        .await
        .expect("binary download bytes");
    assert_eq!(dl_bytes_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        dl_bytes_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let downloaded_bytes = dl_bytes_resp.bytes().await.expect("download bytes");
    assert_eq!(downloaded_bytes.as_ref(), UNSUPPORTED_BINARY);

    // Native Bifrost output tables compare exact seeded `(label, score)` rows for
    // the populated table and confirm zero rows for the empty table.
    let admin_a_client = sdk_client(
        &srv,
        &secrecy::SecretString::from(
            fixture_a["adminKey"]
                .as_str()
                .expect("tenant A adminKey")
                .to_owned(),
        ),
    );
    let bifrost_a = wyrd_client::bifrost::Bifrost::connect_with(
        &admin_a_client,
        wyrd_client::bifrost::BifrostOptions::default(),
    )
    .await
    .expect("bifrost A connects");
    let mut pop_stream = bifrost_a
        .query(&wyrd_spec::vala::api::BifrostQueryRequest {
            sql: format!("SELECT label, score FROM {populated_table} ORDER BY label ASC"),
            params: Vec::new(),
            deadline_ms: Some(30_000),
            profile: false,
            row_limit: None,
        })
        .await
        .expect("populated native table query succeeds");
    let mut pop_rows = Vec::new();
    while let Some(batch) = pop_stream.next_batch().await.expect("pop batch") {
        let labels = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("label col");
        let scores = batch
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("score col");
        for idx in 0..batch.num_rows() {
            pop_rows.push((labels.value(idx).to_owned(), scores.value(idx)));
        }
    }
    let expected_pop_rows: Vec<(String, f64)> = (0..6)
        .map(|i| {
            (
                format!("alpha-{i:04}"),
                0.5 + 0.05 * f64::from(u32::try_from(i).unwrap_or(0)),
            )
        })
        .collect();
    assert_eq!(
        pop_rows.len(),
        expected_pop_rows.len(),
        "populated native table row count: {pop_rows:?}"
    );
    for ((got_label, got_score), (want_label, want_score)) in
        pop_rows.iter().zip(expected_pop_rows.iter())
    {
        assert_eq!(got_label, want_label);
        assert!(
            (got_score - want_score).abs() < 1e-9,
            "score mismatch for {got_label}: got {got_score}, want {want_score}"
        );
    }

    let mut empty_stream = bifrost_a
        .query(&wyrd_spec::vala::api::BifrostQueryRequest {
            sql: format!("SELECT label, score FROM {empty_table}"),
            params: Vec::new(),
            deadline_ms: Some(30_000),
            profile: false,
            row_limit: None,
        })
        .await
        .expect("empty native table query succeeds");
    let mut empty_rows = 0_usize;
    while let Some(batch) = empty_stream.next_batch().await.expect("empty batch") {
        empty_rows += batch.num_rows();
    }
    assert_eq!(empty_rows, 0, "empty native output table has 0 rows");

    // Fetch Tenant B's own artifact UID so cross-tenant A->B byte/preview refusals
    // target a genuine stored object in Tenant B.
    let beta_files_resp = http
        .get(format!(
            "{server}/v1/tenants/exp-beta/experiments/runs/{beta_run_id}/files?limit=50"
        ))
        .header("x-wyrd-access-token", format!("Bearer {admin_b_token}"))
        .send()
        .await
        .expect("tenant B files list");
    assert_eq!(beta_files_resp.status(), reqwest::StatusCode::OK);
    let beta_files_json: Value = beta_files_resp.json().await.expect("beta files json");
    let (beta_artifact_uid, beta_rel_path) = beta_files_json["items"]
        .as_array()
        .expect("beta files items")
        .iter()
        .find(|row| row["path"] == "secrets/beta-note.txt")
        .map(|row| {
            (
                row["artifact"]["uid"]
                    .as_str()
                    .expect("beta artifact.uid")
                    .to_owned(),
                row["relative_path"]
                    .as_str()
                    .expect("beta relative_path")
                    .to_owned(),
            )
        })
        .expect("beta secrets/beta-note.txt file row");

    // 4. Full refusal matrix with exact failure classifications and zero content disclosure:
    // same-tenant denied viewer AND bidirectional cross-tenant A<->B across Runs, files,
    // artifact previews, downloads, and native Bifrost tables.
    let assert_no_alpha_disclosure = |label: &str, body: &str| {
        assert!(
            !body.contains("trial-alpha"),
            "{label} leaked trial-alpha: {body}"
        );
        assert!(
            !body.contains("verified real storage bytes"),
            "{label} leaked readme content: {body}"
        );
        for index in 0..6 {
            let needle = format!("alpha-{index:04}");
            assert!(
                !body.contains(&needle),
                "{label} leaked seeded alpha analytical value {needle}: {body}"
            );
        }
    };
    let assert_no_beta_disclosure = |label: &str, body: &str| {
        assert!(
            !body.contains("beta-secret-run"),
            "{label} leaked beta-secret-run: {body}"
        );
        assert!(
            !body.contains("TENANT_B_CONFIDENTIAL_BYTES"),
            "{label} leaked tenant B bytes: {body}"
        );
        for index in 0..3 {
            let needle = format!("beta-secret-{index:04}");
            assert!(
                !body.contains(&needle),
                "{label} leaked seeded beta analytical value {needle}: {body}"
            );
        }
    };

    // Denied same-tenant viewer: Run search, Run get, Run files, preview, download init, and Bifrost query.
    let denied_search = http
        .post(format!(
            "{server}/v1/tenants/exp-alpha/experiments/runs/search"
        ))
        .header("x-wyrd-access-token", format!("Bearer {denied_a_token}"))
        .json(&wyrd_spec::experiment::RunQuery::default())
        .send()
        .await
        .expect("denied same-tenant run search");
    assert_eq!(denied_search.status(), reqwest::StatusCode::FORBIDDEN);
    let denied_search_text = denied_search.text().await.expect("denied search text");
    assert_no_alpha_disclosure("denied run search", &denied_search_text);
    let denied_search_json: Value =
        serde_json::from_str(&denied_search_text).expect("problem json");
    assert_eq!(
        denied_search_json["code"],
        json!("WYRD_PERMISSION_403_DENIED_RBAC")
    );

    for denied_path in [
        format!("/v1/tenants/exp-alpha/experiments/runs/{alpha_run_id}"),
        format!("/v1/tenants/exp-alpha/experiments/runs/{alpha_run_id}/files?limit=50"),
    ] {
        let resp = http
            .get(format!("{server}{denied_path}"))
            .header("x-wyrd-access-token", format!("Bearer {denied_a_token}"))
            .send()
            .await
            .expect("denied same-tenant read");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::FORBIDDEN,
            "{denied_path}"
        );
        let text = resp.text().await.expect("denied text");
        assert_no_alpha_disclosure(&denied_path, &text);
        let problem: Value = serde_json::from_str(&text).expect("problem json");
        assert_eq!(problem["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));
    }
    for (label, endpoint, body) in [
        (
            "denied preview",
            "cards/preview",
            json!({
                "card_uid": alpha_artifact_uid,
                "relative_path": alpha_rel_path,
                "selection": { "text": {} },
            }),
        ),
        (
            "denied download init",
            "cards/download/init",
            json!({
                "card_uid": binary_artifact_uid,
                "relative_path": binary_rel_path,
            }),
        ),
    ] {
        let resp = http
            .post(format!("{server}/v1/tenants/exp-alpha/{endpoint}"))
            .header("x-wyrd-access-token", format!("Bearer {denied_a_token}"))
            .json(&body)
            .send()
            .await
            .expect(label);
        assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN, "{label}");
        let text = resp.text().await.expect("denied text");
        assert_no_alpha_disclosure(label, &text);
        let problem: Value = serde_json::from_str(&text).expect("problem json");
        assert_eq!(problem["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));
    }

    let denied_a_client = sdk_client(
        &srv,
        &secrecy::SecretString::from(
            fixture_a["deniedKey"]
                .as_str()
                .expect("tenant A deniedKey")
                .to_owned(),
        ),
    );
    let bifrost_denied = wyrd_client::bifrost::Bifrost::connect_with(
        &denied_a_client,
        wyrd_client::bifrost::BifrostOptions::default(),
    )
    .await
    .expect("denied bifrost connects");
    let denied_query_req = wyrd_spec::vala::api::BifrostQueryRequest {
        sql: format!("SELECT label, score FROM {populated_table}"),
        params: Vec::new(),
        deadline_ms: Some(30_000),
        profile: false,
        row_limit: None,
    };
    let denied_sql_err = bifrost_denied
        .query(&denied_query_req)
        .await
        .err()
        .expect("denied same-tenant viewer must not query native output table");
    match &denied_sql_err {
        wyrd_client::bifrost::BifrostClientError::Transport(transport) => {
            assert_eq!(
                transport.code(),
                "WYRD_PERMISSION_403_DENIED_RBAC",
                "denied viewer native table refusal must be RBAC: {transport:?}"
            );
            assert_no_alpha_disclosure("denied native table SDK", &transport.to_string());
        }
        other => panic!("expected Transport RBAC error for denied viewer, got {other:?}"),
    }
    // Inspect the raw HTTP problem response before lossy SDK error reconstruction so
    // actual HTTP status, `detail`, and structured `details` are all verified directly.
    let denied_query_http = http
        .post(format!("{server}/v1/tenants/exp-alpha/query"))
        .header("x-wyrd-access-token", format!("Bearer {denied_a_token}"))
        .json(&denied_query_req)
        .send()
        .await
        .expect("denied viewer raw HTTP native table query");
    assert_eq!(
        denied_query_http.status(),
        reqwest::StatusCode::FORBIDDEN,
        "denied viewer native table query must return HTTP 403"
    );
    let denied_query_raw = denied_query_http
        .text()
        .await
        .expect("denied query raw body");
    assert_no_alpha_disclosure("denied native table HTTP problem", &denied_query_raw);
    let denied_query_problem: Value =
        serde_json::from_str(&denied_query_raw).expect("denied query problem json");
    assert_eq!(
        denied_query_problem["code"],
        json!("WYRD_PERMISSION_403_DENIED_RBAC")
    );

    // Cross-tenant A -> B across Runs, files, preview, download init, and native table.
    for (label, path, expected_status) in [
        (
            "A->B foreign path run",
            format!("/v1/tenants/exp-beta/experiments/runs/{beta_run_id}"),
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "A->B foreign path files",
            format!("/v1/tenants/exp-beta/experiments/runs/{beta_run_id}/files"),
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "A->B own path foreign run",
            format!("/v1/tenants/exp-alpha/experiments/runs/{beta_run_id}"),
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "A->B own path foreign files",
            format!("/v1/tenants/exp-alpha/experiments/runs/{beta_run_id}/files"),
            reqwest::StatusCode::NOT_FOUND,
        ),
    ] {
        let resp = http
            .get(format!("{server}{path}"))
            .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
            .send()
            .await
            .expect(label);
        assert_eq!(resp.status(), expected_status, "{label}");
        assert_no_beta_disclosure(label, &resp.text().await.expect("resp text"));
    }
    for (label, tenant_path, endpoint, expected_status) in [
        (
            "A->B own path foreign preview",
            "exp-alpha",
            "cards/preview",
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "A->B own path foreign download",
            "exp-alpha",
            "cards/download/init",
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "A->B foreign path preview",
            "exp-beta",
            "cards/preview",
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "A->B foreign path download",
            "exp-beta",
            "cards/download/init",
            reqwest::StatusCode::NOT_FOUND,
        ),
    ] {
        let body = if endpoint == "cards/preview" {
            json!({
                "card_uid": beta_artifact_uid,
                "relative_path": beta_rel_path,
                "selection": { "text": {} },
            })
        } else {
            json!({
                "card_uid": beta_artifact_uid,
                "relative_path": beta_rel_path,
            })
        };
        let resp = http
            .post(format!("{server}/v1/tenants/{tenant_path}/{endpoint}"))
            .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
            .json(&body)
            .send()
            .await
            .expect(label);
        assert_eq!(resp.status(), expected_status, "{label}");
        assert_no_beta_disclosure(label, &resp.text().await.expect("resp text"));
    }
    let a_to_b_query_req = wyrd_spec::vala::api::BifrostQueryRequest {
        sql: format!("SELECT label, score FROM {beta_table}"),
        params: Vec::new(),
        deadline_ms: Some(30_000),
        profile: false,
        row_limit: None,
    };
    let a_to_b_sql_err = bifrost_a
        .query(&a_to_b_query_req)
        .await
        .err()
        .expect("tenant A must not query tenant B's native table");
    match &a_to_b_sql_err {
        wyrd_client::bifrost::BifrostClientError::Transport(transport) => {
            assert_eq!(
                transport.status(),
                404,
                "A->B native table refusal must conceal foreign table as 404, got: {transport:?}"
            );
            assert_eq!(
                transport.code(),
                "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND",
                "A->B native table refusal must return foreign-table concealment code: {transport:?}"
            );
            assert_no_beta_disclosure("A->B native table SDK", &transport.to_string());
        }
        other => panic!("expected Transport refusal for A->B native table, got {other:?}"),
    }
    let a_to_b_query_http = http
        .post(format!("{server}/v1/tenants/exp-alpha/query"))
        .header("x-wyrd-access-token", format!("Bearer {admin_a_token}"))
        .json(&a_to_b_query_req)
        .send()
        .await
        .expect("A->B raw HTTP native table query");
    assert_eq!(
        a_to_b_query_http.status(),
        reqwest::StatusCode::NOT_FOUND,
        "A->B native table query must return HTTP 404"
    );
    let a_to_b_query_raw = a_to_b_query_http.text().await.expect("A->B query raw body");
    assert_no_beta_disclosure("A->B native table HTTP problem", &a_to_b_query_raw);
    let a_to_b_query_problem: Value =
        serde_json::from_str(&a_to_b_query_raw).expect("A->B query problem json");
    assert_eq!(
        a_to_b_query_problem["code"],
        json!("WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND")
    );

    // Cross-tenant B -> A across Runs, files, preview, download init, and native table.
    for (label, path, expected_status) in [
        (
            "B->A foreign path run",
            format!("/v1/tenants/exp-alpha/experiments/runs/{alpha_run_id}"),
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "B->A foreign path files",
            format!("/v1/tenants/exp-alpha/experiments/runs/{alpha_run_id}/files"),
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "B->A own path foreign run",
            format!("/v1/tenants/exp-beta/experiments/runs/{alpha_run_id}"),
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "B->A own path foreign files",
            format!("/v1/tenants/exp-beta/experiments/runs/{alpha_run_id}/files"),
            reqwest::StatusCode::NOT_FOUND,
        ),
    ] {
        let resp = http
            .get(format!("{server}{path}"))
            .header("x-wyrd-access-token", format!("Bearer {admin_b_token}"))
            .send()
            .await
            .expect(label);
        assert_eq!(resp.status(), expected_status, "{label}");
        assert_no_alpha_disclosure(label, &resp.text().await.expect("resp text"));
    }
    for (label, tenant_path, endpoint, expected_status) in [
        (
            "B->A own path foreign preview",
            "exp-beta",
            "cards/preview",
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "B->A own path foreign download",
            "exp-beta",
            "cards/download/init",
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "B->A foreign path preview",
            "exp-alpha",
            "cards/preview",
            reqwest::StatusCode::NOT_FOUND,
        ),
        (
            "B->A foreign path download",
            "exp-alpha",
            "cards/download/init",
            reqwest::StatusCode::NOT_FOUND,
        ),
    ] {
        let body = if endpoint == "cards/preview" {
            json!({
                "card_uid": alpha_artifact_uid,
                "relative_path": alpha_rel_path,
                "selection": { "text": {} },
            })
        } else {
            json!({
                "card_uid": binary_artifact_uid,
                "relative_path": binary_rel_path,
            })
        };
        let resp = http
            .post(format!("{server}/v1/tenants/{tenant_path}/{endpoint}"))
            .header("x-wyrd-access-token", format!("Bearer {admin_b_token}"))
            .json(&body)
            .send()
            .await
            .expect(label);
        assert_eq!(resp.status(), expected_status, "{label}");
        assert_no_alpha_disclosure(label, &resp.text().await.expect("resp text"));
    }
    let admin_b_client = sdk_client(
        &srv,
        &secrecy::SecretString::from(
            fixture_b["adminKey"]
                .as_str()
                .expect("tenant B adminKey")
                .to_owned(),
        ),
    );
    let bifrost_b = wyrd_client::bifrost::Bifrost::connect_with(
        &admin_b_client,
        wyrd_client::bifrost::BifrostOptions::default(),
    )
    .await
    .expect("bifrost B connects");
    let b_to_a_query_req = wyrd_spec::vala::api::BifrostQueryRequest {
        sql: format!("SELECT label, score FROM {populated_table}"),
        params: Vec::new(),
        deadline_ms: Some(30_000),
        profile: false,
        row_limit: None,
    };
    let b_to_a_sql_err = bifrost_b
        .query(&b_to_a_query_req)
        .await
        .err()
        .expect("tenant B must not query tenant A's native table");
    match &b_to_a_sql_err {
        wyrd_client::bifrost::BifrostClientError::Transport(transport) => {
            assert_eq!(
                transport.status(),
                404,
                "B->A native table refusal must conceal foreign table as 404, got: {transport:?}"
            );
            assert_eq!(
                transport.code(),
                "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND",
                "B->A native table refusal must return foreign-table concealment code: {transport:?}"
            );
            assert_no_alpha_disclosure("B->A native table SDK", &transport.to_string());
        }
        other => panic!("expected Transport refusal for B->A native table, got {other:?}"),
    }
    let b_to_a_query_http = http
        .post(format!("{server}/v1/tenants/exp-beta/query"))
        .header("x-wyrd-access-token", format!("Bearer {admin_b_token}"))
        .json(&b_to_a_query_req)
        .send()
        .await
        .expect("B->A raw HTTP native table query");
    assert_eq!(
        b_to_a_query_http.status(),
        reqwest::StatusCode::NOT_FOUND,
        "B->A native table query must return HTTP 404"
    );
    let b_to_a_query_raw = b_to_a_query_http.text().await.expect("B->A query raw body");
    assert_no_alpha_disclosure("B->A native table HTTP problem", &b_to_a_query_raw);
    let b_to_a_query_problem: Value =
        serde_json::from_str(&b_to_a_query_raw).expect("B->A query problem json");
    assert_eq!(
        b_to_a_query_problem["code"],
        json!("WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND")
    );

    let browser = run_ui_vitest(UiVitestRequest {
        suite: ActiveUiSuite::Experiment,
        verify_origins: &[&origin],
        fixture: json!({ "origin": origin, "tenantA": fixture_a, "tenantB": fixture_b }),
        filter: None,
        required_cases: UI_CASES,
    })
    .await;
    srv.shutdown().await.expect("server shuts down");
    browser.expect("every browser case passes");
}
