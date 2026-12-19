//! Compiled-CLI journey for browser RUM source maps: CI injects build debug
//! ids into its output, uploads the maps, and a browser error carrying those
//! ids resolves to original frames on a real server. The stored browser
//! events retain until the tenant administrator sets their horizon.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Output};

use assert_cmd::prelude::*;
use chrono::{Duration, Utc};
use secrecy::ExposeSecret as _;
use serde_json::Value;
use uuid::Uuid;
use wyrd_client::WyrdClient;
use wyrd_client::config::ClientConfig;
use wyrd_client::rum::{
    Rum, RumApplicationName, RumApplicationWrite, RumBatch, RumError, RumErrorDetail,
    RumErrorSource, RumEvent, RumEventBody, RumMappingStatus, RumSdk,
};
use wyrd_client::transport::HttpConfig;
use wyrd_testing::Bootstrap;
use wyrd_testing::WyrdTestServer;

/// A map of `function add(a,b){return a+b}` minified onto line 1, whose
/// column 11 is `add` at `src/math.ts:1:1`.
const MAP: &str = r#"{"version":3,"sources":["src/math.ts"],"sourceRoot":"webpack://","names":["add"],"mappings":"AAAA,UAAAA,iBACE;"}"#;

/// Runs `wyrd rum sourcemaps <args>` with `token` as the only credential and
/// an empty configuration home.
///
/// # Panics
/// Panics when the configuration home cannot be created, the compiled
/// `wyrd` binary is missing, or the command cannot run to completion.
fn sourcemaps(args: &[&str], token: &str) -> Output {
    let empty_config = tempfile::tempdir().expect("empty config home");
    Command::cargo_bin("wyrd")
        .expect("wyrd binary")
        .args(["rum", "sourcemaps"])
        .args(args)
        .env("WYRD_CONFIG_HOME", empty_config.path())
        .env("WYRD_API_KEY", token)
        .env_remove("WYRD_ACCESS_TOKEN")
        .env_remove("WYRD_WORKLOAD_TOKEN")
        .env_remove("WYRD_TENANT")
        .output()
        .expect("compiled rum command runs")
}

/// Runs `wyrd expiration <args>` against `server` with `token` as the only
/// credential and an empty configuration home.
///
/// # Panics
/// Panics when the configuration home cannot be created, the compiled
/// `wyrd` binary is missing, or the command cannot run to completion.
fn expiration(args: &[&str], server: &str, token: &str) -> Output {
    let empty_config = tempfile::tempdir().expect("empty config home");
    Command::cargo_bin("wyrd")
        .expect("wyrd binary")
        .arg("expiration")
        .args(args)
        .env("WYRD_CONFIG_HOME", empty_config.path())
        .env("WYRD_SERVER_URL", server)
        .env("WYRD_API_KEY", token)
        .env_remove("WYRD_ACCESS_TOKEN")
        .env_remove("WYRD_WORKLOAD_TOKEN")
        .env_remove("WYRD_TENANT")
        .output()
        .expect("compiled expiration command runs")
}

/// The JSON stdout of a successful command.
///
/// # Panics
/// Panics when the command failed or stdout is not JSON.
fn ok_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("stdout is JSON")
}

/// Writes a build directory holding `assets/app.js` and its map.
///
/// # Panics
/// Panics when a file cannot be written.
fn build(dir: &Path) {
    let assets = dir.join("assets");
    std::fs::create_dir(&assets).expect("assets dir");
    std::fs::write(
        assets.join("app.js"),
        "function add(a,b){return a+b}\n//# sourceMappingURL=app.js.map\n",
    )
    .expect("bundle writes");
    std::fs::write(assets.join("app.js.map"), MAP).expect("map writes");
}

/// CI injects debug ids, reinjection keeps them, and the upload registers
/// the map under the served path and its debug id; an error from the
/// injected bundle that names the debug id resolves even though the upload
/// used another release label, and an upload under an unknown application
/// is refused with the server's stable code. The tenant's stored browser
/// events are listed as expirable with no policy, so they retain, and the
/// administrator can set and clear their horizon.
///
/// # Panics
/// Panics when a command, ingest, or read differs from that outcome.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn injected_maps_upload_and_resolve_by_debug_id() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let endpoint = server.base_url().expect("server is bound").to_owned();
    let admin = server
        .bootstrap_service("cli_rum_admin", &["admin"])
        .await
        .expect("administrator bootstraps");
    let root = admin.card_ref().expect("a Service has a root").clone();
    let Bootstrap::Machine { api_key, .. } = admin else {
        panic!("expected a machine principal");
    };
    let key = api_key.expose_secret().to_owned();
    let client = WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: endpoint.clone(),
            ..HttpConfig::default()
        },
        credential: Some(api_key),
        ..ClientConfig::default()
    })
    .expect("client builds");
    let rum = Rum::connect_with(&client).await.expect("handle connects");
    let storefront = RumApplicationName::new("storefront").expect("name");
    rum.put_application(
        &storefront,
        &RumApplicationWrite {
            service: root.name.clone(),
            environments: BTreeSet::from(["production".to_owned()]),
        },
    )
    .await
    .expect("application registers");

    let dir = tempfile::tempdir().expect("build dir");
    build(dir.path());
    let dist = dir.path().to_str().expect("UTF-8 path");
    let injected = ok_json(&sourcemaps(&["inject", dist], &key));
    let debug_id: Uuid = serde_json::from_value(injected[0]["debug_id"].clone()).expect("id");
    assert_eq!(injected.as_array().map(Vec::len), Some(1));
    assert_eq!(ok_json(&sourcemaps(&["inject", dist], &key)), injected);

    let upload = |application: &str| {
        sourcemaps(
            &[
                "upload",
                dist,
                "--application",
                application,
                "--release",
                "ci-build",
                "--url-prefix",
                "/static",
                "--server",
                &endpoint,
            ],
            &key,
        )
    };
    let refused = upload("unregistered");
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    let problem: Value = stderr
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("stderr holds a problem: {stderr}"));
    assert_eq!(problem["code"], "WYRD_RUM_404_NOT_FOUND");
    let uploaded = ok_json(&upload("storefront"));
    assert_eq!(uploaded[0]["minified_path"], "/static/assets/app.js");
    assert_eq!(uploaded[0]["debug_id"], debug_id.to_string());

    let asset = "https://shop.example/static/assets/app.js";
    let error = RumEvent {
        event_id: Uuid::now_v7(),
        session_id: Uuid::now_v7(),
        view_id: None,
        sequence: 1,
        client_time: Utc::now(),
        user_id: None,
        body: RumEventBody::Error {
            error: RumError {
                source: RumErrorSource::Error,
                error_type: "TypeError".to_owned(),
                message: "b is undefined".to_owned(),
                stack: Some(format!(
                    "TypeError: b is undefined\n    at add ({asset}:1:11)"
                )),
                debug_ids: BTreeMap::from([(asset.to_owned(), debug_id)]),
            },
        },
    };
    let event_id = error.event_id;
    rum.ingest(
        &storefront,
        &RumBatch {
            batch_id: Uuid::now_v7(),
            release: root.version.to_string(),
            environment: "production".to_owned(),
            sample_rate: 1.0,
            sdk: RumSdk {
                name: "wyrd-browser".to_owned(),
                version: "0.1.0".to_owned(),
            },
            events: vec![error],
        },
    )
    .await
    .expect("ingests");
    server.flush_bifrost().await.expect("rows publish");
    let instant = |at: chrono::DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let detail: RumErrorDetail = client
        .request_json(
            reqwest::Method::GET,
            &format!(
                "/v1/tenants/test-tenant-1/rum/applications/storefront/errors/{event_id}?from={}&to={}",
                instant(Utc::now() - Duration::hours(1)),
                instant(Utc::now() + Duration::hours(1)),
            ),
            None::<&()>,
        )
        .await
        .expect("error reads over HTTP");
    assert_eq!(detail.mapping.status, RumMappingStatus::Resolved);
    assert_eq!(
        detail.mapping.frames.expect("frames")[0]
            .original
            .as_ref()
            .map(|frame| frame.file.as_str()),
        Some("webpack://src/math.ts")
    );

    let events = "bifrost.rum.events";
    let listed = ok_json(&expiration(&["list"], &endpoint, &key));
    let row = listed["tables"]
        .as_array()
        .and_then(|tables| {
            tables
                .iter()
                .find(|row| row["namespace"] == "bifrost.rum" && row["name"] == "events")
        })
        .unwrap_or_else(|| panic!("the browser events table is expirable: {listed}"));
    assert_eq!(
        (row["policy"].clone(), row["effective"].clone()),
        (Value::Null, Value::Null),
        "no tenant policy means retain"
    );
    let set = ok_json(&expiration(
        &["set", "--table", events, "--days", "30"],
        &endpoint,
        &key,
    ));
    assert_eq!(
        set["effective"],
        serde_json::json!({ "amount": 30, "unit": "days" })
    );
    let cleared = ok_json(&expiration(&["clear", "--table", events], &endpoint, &key));
    assert_eq!(
        (cleared["policy"].clone(), cleared["effective"].clone()),
        (Value::Null, Value::Null)
    );
    server.shutdown().await.expect("server stops");
}
