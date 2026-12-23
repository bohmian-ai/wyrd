//! Browser RUM admission against tenant resource budgets through the real
//! client and a bound server.
//!
//! RUM events are staged on the Scribe outbox, bypassing the Gate, and
//! source maps are standalone objects, so each route checks the shared
//! tenant policy itself before accepting new work.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use uuid::Uuid;
use wyrd_client::WyrdClient;
use wyrd_client::config::ClientConfig;
use wyrd_client::rum::{
    Rum, RumApplicationName, RumApplicationWrite, RumBatch, RumError, RumErrorSource, RumEvent,
    RumEventBody, RumSdk,
};
use wyrd_client::transport::HttpConfig;
use wyrd_spec::error::WyrdError;
use wyrd_spec::rum::RumSourceArtifactIdentity;
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

/// Sets the fixture tenant's own ingress and object-capacity budgets, both
/// 10 bytes with `on_exhaustion`, and publishes 10 measured bytes of each.
///
/// # Panics
/// Panics when the usage cannot be published.
async fn exhaust(server: &WyrdTestServer, on_exhaustion: &str) {
    let state = server.state();
    let rules = json!({
        "bifrost_ingress": {
            "period": "calendar_day_utc", "bytes": 10, "on_exhaustion": on_exhaustion,
        },
        "object_storage": { "bytes": 10, "on_exhaustion": on_exhaustion },
    });
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            server.data_tenant_id(),
            &serde_json::from_value(rules).expect("valid resource rules"),
            10,
        )
        .await;
}

/// Asserts `error` is the budget refusal naming exactly `resource`.
///
/// # Panics
/// Panics when `error` is another refusal or names other budgets.
fn assert_refused(error: &WyrdError, resource: &str) {
    let WyrdError::ResourceBudgetExceeded { details, .. } = error else {
        panic!("a budget refusal, got {error:?}");
    };
    let resources: Vec<_> = details["violations"]
        .as_array()
        .expect("violations")
        .iter()
        .map(|violation| violation["resource"].clone())
        .collect();
    assert_eq!(resources, [json!(resource)], "{details}");
}

/// One browser error batch of a single event.
fn batch(release: &str) -> RumBatch {
    RumBatch {
        batch_id: Uuid::now_v7(),
        release: release.to_owned(),
        environment: "production".to_owned(),
        sample_rate: 1.0,
        sdk: RumSdk {
            name: "wyrd-browser".to_owned(),
            version: "0.1.0".to_owned(),
        },
        events: vec![RumEvent {
            event_id: Uuid::now_v7(),
            session_id: Uuid::now_v7(),
            view_id: None,
            sequence: 1,
            client_time: chrono::Utc::now(),
            user_id: None,
            body: RumEventBody::Error {
                error: RumError {
                    source: RumErrorSource::Error,
                    error_type: "TypeError".to_owned(),
                    message: "b is undefined".to_owned(),
                    stack: None,
                    debug_ids: BTreeMap::new(),
                },
            },
        }],
    }
}

/// Exhausted `reject` budgets refuse a new browser batch (ingress) and a new
/// source map (object capacity) with the typed refusal before storing
/// either, while the map uploaded earlier stays listed and deletable; under
/// exhausted `allow_and_report` budgets the refused batch is then stored
/// whole, as new, and a map uploads.
///
/// # Panics
/// Panics when refused work is accepted or stored, refused with another
/// code, or reads, deletion or reported work fail.
#[tokio::test(flavor = "multi_thread")]
async fn exhausted_budgets_refuse_new_browser_events_and_source_maps() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let admin = server
        .bootstrap_service("rum_budget_admin", &["admin"])
        .await
        .expect("administrator bootstraps");
    let root = admin.card_ref().expect("a Service has a root").clone();
    let Bootstrap::Machine { api_key, .. } = admin else {
        panic!("expected a machine principal");
    };
    let client = WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: server.base_url().expect("server is bound").to_owned(),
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
    let identity = |path: &str| RumSourceArtifactIdentity {
        release: "ci-build".to_owned(),
        minified_path: Some(path.to_owned()),
        debug_id: None,
    };
    let map = br#"{"version":3,"sources":[],"names":[],"mappings":""}"#.to_vec();
    let accepted = rum
        .upload_source(&storefront, &identity("/static/app.js"), map.clone())
        .await
        .expect("a map uploads before exhaustion");

    exhaust(&server, "reject").await;
    let refused_batch = batch(&root.version.to_string());
    let refused = rum
        .ingest(&storefront, &refused_batch)
        .await
        .expect_err("a new batch is refused");
    assert_refused(&refused, "bifrost_ingress");
    let refused = rum
        .upload_source(&storefront, &identity("/static/new.js"), map.clone())
        .await
        .expect_err("a new map is refused");
    assert_refused(&refused, "object_storage");
    let listed = rum.sources(&storefront).await.expect("sources read");
    assert_eq!(
        listed
            .artifacts
            .iter()
            .map(|artifact| artifact.artifact_id)
            .collect::<Vec<_>>(),
        [accepted.artifact_id],
        "the refused map was not stored"
    );
    rum.delete_source(&storefront, accepted.artifact_id)
        .await
        .expect("deletion stays available");
    assert!(
        rum.sources(&storefront)
            .await
            .expect("sources read")
            .artifacts
            .is_empty()
    );

    exhaust(&server, "allow_and_report").await;
    let receipt = rum
        .ingest(&storefront, &refused_batch)
        .await
        .expect("a tracking budget admits the batch");
    assert_eq!(
        (receipt.accepted, receipt.duplicates),
        (1, 0),
        "the refused batch stored nothing"
    );
    rum.upload_source(&storefront, &identity("/static/new.js"), map)
        .await
        .expect("a tracking budget admits a map");
    server.shutdown().await.expect("server stops");
}

/// Browser RUM ingestion executes zero PostgreSQL writes: intra-batch
/// duplicate event ids collapse in memory and retried batches rely on
/// Scribe's deterministic batch-id fence without `wyrd.rum_event_receipts`.
///
/// # Panics
/// Panics when server setup fails, RUM ingest fails, or Postgres receives any
/// write statement during ingest.
#[tokio::test(flavor = "multi_thread")]
async fn rum_ingest_writes_no_postgres_rows_and_deduplicates_within_batch() {
    let capture = StatementCapture::installed(&["ingest"]);
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let admin = server
        .bootstrap_service("rum_no_pg_admin", &["admin"])
        .await
        .expect("administrator bootstraps");
    let root = admin.card_ref().expect("a Service has a root").clone();
    let Bootstrap::Machine { api_key, .. } = admin else {
        panic!("expected a machine principal");
    };
    let client = WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: server.base_url().expect("server is bound").to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(api_key),
        ..ClientConfig::default()
    })
    .expect("client builds");
    let rum = Rum::connect_with(&client).await.expect("handle connects");
    let storefront = RumApplicationName::new("storefront-no-pg").expect("valid name");
    rum.put_application(
        &storefront,
        &RumApplicationWrite {
            service: root.name.clone(),
            environments: BTreeSet::from(["production".to_owned()]),
        },
    )
    .await
    .expect("application writes");

    let payload = batch(&root.version.to_string());

    let _ = capture.take();
    let receipt = rum.ingest(&storefront, &payload).await.expect("ingests");
    let writes: Vec<(String, String)> = capture
        .take()
        .into_iter()
        .filter(|(_, stmt)| {
            let upper = stmt.to_ascii_uppercase();
            upper.contains("INSERT INTO")
                || upper.contains("UPDATE ")
                || upper.contains("DELETE FROM")
        })
        .collect();
    assert_eq!((receipt.accepted, receipt.duplicates), (1, 0));
    assert!(
        writes.is_empty(),
        "RUM ingest must execute zero Postgres writes, saw: {writes:?}"
    );
    let retried = rum
        .ingest(&storefront, &payload)
        .await
        .expect("retry ingests");
    assert_eq!((retried.accepted, retried.duplicates), (1, 0));
    server.shutdown().await.expect("server stops");
}
