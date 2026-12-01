//! A team registers a browser application against its Service, the browser
//! relay sends event batches that land once with server-stamped context, and
//! CI uploads private source maps that resolve minified error stacks only for
//! callers who may read source. The events feed shared Service charts run as
//! each viewer and usage accounting, and never platform diagnostics.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;
use wyrd_ai::analytics::{
    AnalyticsAssociation, AnalyticsDefinition, AssetRevisionRef, ChartDefinition, ChartQuery,
    CreateAnalyticsAssetRequest, ExecuteAnalyticsRequest, ExecutionOutcome, ExecutionSelections,
    ExecutionTarget, QueryDefinition, ServiceScope, Visualization,
};
use wyrd_ai::bifrost::{BifrostOptions, QueryParam};
use wyrd_ai::platform::TraceSearchRequest;
use wyrd_ai::rum::{
    RumApplicationName, RumApplicationPage, RumApplicationWrite, RumBatch, RumError,
    RumErrorSource, RumEvent, RumEventBody, RumLoadingType, RumMappingStatus, RumRange, RumSdk,
    RumSourceArtifactIdentity, RumStackFrame, RumView, RumVitalSupport,
};
use wyrd_ai::usage::{UsageGranularity, UsageQuery, UsageReport, UsageSource};
use wyrd_ai::{Analytics, Bifrost, Platform, Rum, Usage};
use wyrd_testing::server::{WyrdTestServer, WyrdTestServerBuilder};

use crate::support::Deployment;

/// The minified asset every story's error stack runs in.
const ASSET: &str = "https://shop.example/assets/app.js";

/// A map of `function add(a,b){return a+b}` minified onto line 1, whose
/// column 11 is `add` at `src/math.ts:1:1`. Its `sourcesContent` must never
/// reach a reader.
const MAP: &str = r#"{"version":3,"sources":["src/math.ts"],"sourceRoot":"webpack://",
    "names":["add"],"mappings":"AAAA,UAAAA,iBACE;","sourcesContent":["secret source"]}"#;

/// The denial code of a missing permission.
const DENIED: &str = "WYRD_PERMISSION_403_DENIED_RBAC";

/// The application every story registers.
///
/// # Panics
/// Panics when the name is invalid.
fn storefront() -> RumApplicationName {
    RumApplicationName::new("storefront").expect("application name")
}

/// The hour around now, which every story's reads cover.
fn now_range() -> RumRange {
    RumRange {
        from: Utc::now() - Duration::hours(1),
        to: Utc::now() + Duration::hours(1),
        limit: None,
    }
}

/// One event of `session` with `body`.
fn event(session: Uuid, sequence: u64, at: DateTime<Utc>, body: RumEventBody) -> RumEvent {
    RumEvent {
        event_id: Uuid::now_v7(),
        session_id: session,
        view_id: None,
        sequence,
        client_time: at,
        user_id: None,
        body,
    }
}

/// A route-change view of `/checkout`.
fn view() -> RumEventBody {
    RumEventBody::View {
        view: RumView {
            name: "/checkout".to_owned(),
            loading_type: RumLoadingType::RouteChange,
            vital_support: RumVitalSupport {
                lcp: true,
                inp: true,
                cls: true,
            },
        },
    }
}

/// An uncaught `TypeError` thrown at [`ASSET`] line 1, column 11.
fn type_error() -> RumEventBody {
    type_error_in(BTreeMap::new())
}

/// [`type_error`] from a bundle whose files registered `debug_ids`.
fn type_error_in(debug_ids: BTreeMap<String, Uuid>) -> RumEventBody {
    RumEventBody::Error {
        error: RumError {
            source: RumErrorSource::Error,
            error_type: "TypeError".to_owned(),
            message: "b is undefined".to_owned(),
            stack: Some(format!(
                "TypeError: b is undefined\n    at add ({ASSET}:1:11)"
            )),
            debug_ids,
        },
    }
}

/// A batch of `events` from release `release` in production.
fn batch(release: &str, events: Vec<RumEvent>) -> RumBatch {
    RumBatch {
        batch_id: Uuid::now_v7(),
        release: release.to_owned(),
        environment: "production".to_owned(),
        sample_rate: 0.5,
        sdk: RumSdk {
            name: "wyrd-browser".to_owned(),
            version: "0.1.0".to_owned(),
        },
        events,
    }
}

/// A deployment whose administrator registered [`storefront`] on its own
/// fixture Service, with that Service's exact version as the release, and
/// the administrator's RUM handle.
///
/// # Panics
/// Panics when the application cannot register.
async fn registered() -> (Deployment, Rum, String) {
    registered_with(WyrdTestServer::builder()).await
}

/// [`registered`] on a server built from `builder`.
///
/// # Panics
/// Panics when the application cannot register.
async fn registered_with(builder: WyrdTestServerBuilder) -> (Deployment, Rum, String) {
    let deployment = Deployment::start_with(builder).await;
    let rum = Rum::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let root = deployment.admin_root().clone();
    let application = rum
        .put_application(
            &storefront(),
            &RumApplicationWrite {
                service: root.name.clone(),
                environments: BTreeSet::from(["production".to_owned()]),
            },
        )
        .await
        .expect("application registers");
    assert_eq!(application.service, root.name);
    (deployment, rum, root.version.to_string())
}

/// The RUM handle of a principal holding exactly `permissions`.
///
/// # Panics
/// Panics when the principal cannot bootstrap or the handle cannot connect.
async fn scoped(deployment: &Deployment, name: &str, permissions: &[&str]) -> Rum {
    let key = deployment.scoped_key(name, permissions).await;
    Rum::connect_with(&deployment.client(&key))
        .await
        .expect("handle connects")
}

/// One stored row's server-stamped context.
#[derive(Debug, PartialEq, Deserialize)]
struct Stamped {
    /// The application identity.
    application_id: String,
    /// The exact Service version that ran in the browser.
    workload_card_uid: String,
    /// The exact Service version the release resolved to.
    subject_card_uid: String,
    /// The batch release.
    release: String,
    /// Stored rows of this event.
    n: i64,
}

/// One batch lands once in Bifrost with the application, exact Service
/// version, and ingestion time stamped by the server; a retried batch and a
/// replay of its events under another batch store nothing twice.
///
/// # Panics
/// Panics when ingest or a read fails, or an event is stored twice.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_batch_lands_once_with_server_context() {
    let (deployment, rum, release) = registered().await;
    let session = Uuid::now_v7();
    let sent_at = Utc::now();
    let first = batch(
        &release,
        vec![
            event(session, 1, sent_at, view()),
            event(session, 2, sent_at, type_error()),
        ],
    );

    let receipt = rum.ingest(&storefront(), &first).await.expect("ingests");
    assert_eq!((receipt.accepted, receipt.duplicates), (2, 0));
    let retried = rum
        .ingest(&storefront(), &first)
        .await
        .expect("retry ingests");
    assert_eq!(
        (retried.accepted, retried.duplicates),
        (2, 0),
        "a retried batch is accepted again"
    );
    let replay = RumBatch {
        batch_id: Uuid::now_v7(),
        ..first.clone()
    };
    let replayed = rum
        .ingest(&storefront(), &replay)
        .await
        .expect("replay ingests");
    assert_eq!((replayed.accepted, replayed.duplicates), (0, 2));
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");

    let application = rum.application(&storefront()).await.expect("reads");
    let root = deployment.admin_root();
    let stamped: Vec<Stamped> = Bifrost::connect_with(
        &deployment.admin(),
        BifrostOptions::default(),
    )
    .await
    .expect("Bifrost connects")
    .sql_as(
        "SELECT application_id, workload_card_uid, subject_card_uid, release, count(*) AS n \
             FROM bifrost.rum.events WHERE session_id = $1 \
             GROUP BY application_id, workload_card_uid, subject_card_uid, release",
        &[QueryParam::String(session.to_string())],
    )
    .await
    .expect("events query");
    assert_eq!(
        stamped,
        [Stamped {
            application_id: application.application_id.to_string(),
            workload_card_uid: root.uid.clone().expect("root uid").to_string(),
            subject_card_uid: root.uid.clone().expect("root uid").to_string(),
            release: release.clone(),
            n: 2,
        }]
    );

    let timeline = rum
        .session(&storefront(), session, &now_range())
        .await
        .expect("timeline reads");
    assert_eq!(
        timeline
            .events
            .iter()
            .map(|stored| stored.event.clone())
            .collect::<Vec<_>>(),
        first.events
    );
    for stored in &timeline.events {
        assert_eq!(
            (stored.release.as_str(), stored.environment.as_str()),
            (release.as_str(), "production")
        );
        assert!(stored.ingested_at >= sent_at - Duration::seconds(1));
    }
    let sessions = rum
        .sessions(&storefront(), &now_range())
        .await
        .expect("sessions read");
    assert_eq!(sessions.sessions.len(), 1);
    assert_eq!(
        (
            sessions.sessions[0].views,
            sessions.sessions[0].errors,
            sessions.sessions[0].events
        ),
        (1, 1, 2)
    );
    let errors = rum
        .errors(&storefront(), &now_range())
        .await
        .expect("errors read");
    assert_eq!(errors.groups.len(), 1);
    assert_eq!((errors.groups[0].count, errors.groups[0].sessions), (1, 1));
    deployment.shutdown().await;
}

/// Malformed batches, an unregistered release or environment, a caller
/// without record-write, and another tenant are refused before anything
/// stores, and another tenant cannot see the application.
///
/// # Panics
/// Panics when a refused batch is accepted or refused with another code.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn foreign_and_malformed_batches_are_refused() {
    let (deployment, rum, release) = registered().await;
    let session = Uuid::now_v7();
    let good = || batch(&release, vec![event(session, 1, Utc::now(), view())]);

    let refusals = [
        (
            "unregistered release",
            RumBatch {
                release: "9.9.9".to_owned(),
                ..good()
            },
        ),
        (
            "foreign environment",
            RumBatch {
                environment: "staging".to_owned(),
                ..good()
            },
        ),
        (
            "UUIDv4 batch id",
            RumBatch {
                batch_id: Uuid::new_v4(),
                ..good()
            },
        ),
        (
            "out-of-range sample rate",
            RumBatch {
                sample_rate: 0.0,
                ..good()
            },
        ),
        (
            "empty batch",
            RumBatch {
                events: Vec::new(),
                ..good()
            },
        ),
    ];
    for (case, refused) in refusals {
        let error = rum.ingest(&storefront(), &refused).await.expect_err(case);
        assert_eq!(error.code(), "WYRD_RUM_400_INVALID_REQUEST", "{case}");
    }

    let viewer = scoped(
        &deployment,
        "rum_viewer",
        &["cards:read", "bifrost_query:read"],
    )
    .await;
    assert_eq!(
        viewer
            .ingest(&storefront(), &good())
            .await
            .expect_err("a reader cannot ingest")
            .code(),
        DENIED
    );
    let other =
        Rum::connect_with(&deployment.client(&deployment.other_tenant_admin("other").await))
            .await
            .expect("other tenant connects");
    assert_eq!(
        other
            .ingest(&storefront(), &good())
            .await
            .expect_err("another tenant has no such application")
            .code(),
        "WYRD_RUM_404_NOT_FOUND"
    );
    assert!(
        other
            .applications(&RumApplicationPage::default())
            .await
            .expect("other tenant lists")
            .applications
            .is_empty()
    );

    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    assert!(
        rum.sessions(&storefront(), &now_range())
            .await
            .expect("sessions read")
            .sessions
            .is_empty(),
        "no refused batch stored an event"
    );
    deployment.shutdown().await;
}

/// The relay's credential scopes ingest to the application's Service: the
/// Service's own runtime account, rooted at the release, ingests; a relay
/// rooted at another Service, or a family account that selected no root, is
/// refused before anything stores.
///
/// # Panics
/// Panics when a relay outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn ingest_is_scoped_to_the_application_service() {
    let (deployment, _, release) = registered().await;
    let root = deployment.admin_root().clone();
    let relay = Rum::connect_with(&deployment.service_client(&root).await)
        .await
        .expect("relay connects");
    let receipt = relay
        .ingest(
            &storefront(),
            &batch(&release, vec![event(Uuid::now_v7(), 1, Utc::now(), view())]),
        )
        .await
        .expect("the Service's own relay ingests");
    assert_eq!(receipt.accepted, 1);

    let other = deployment
        .server()
        .bootstrap_service("other_relay", &["admin"])
        .await
        .expect("another Service bootstraps");
    let other_root = other.card_ref().expect("other root").clone();
    let key = match other {
        wyrd_testing::Bootstrap::Machine { api_key, .. } => {
            secrecy::ExposeSecret::expose_secret(&api_key).to_owned()
        }
        wyrd_testing::Bootstrap::User { .. } => panic!("expected a machine principal"),
    };
    let foreign = Rum::connect_with(&deployment.rooted(&key, &other_root))
        .await
        .expect("foreign relay connects");
    assert_eq!(
        foreign
            .ingest(
                &storefront(),
                &batch(&release, vec![event(Uuid::now_v7(), 1, Utc::now(), view())]),
            )
            .await
            .expect_err("a relay of another Service is refused")
            .code(),
        "WYRD_VALA_403_BIFROST_CARD_SCOPE"
    );
    let (_, family_key) = crate::support::runtime_account(&deployment.admin(), &root).await;
    let rootless = Rum::connect_with(&deployment.client(&family_key))
        .await
        .expect("rootless relay connects");
    assert_eq!(
        rootless
            .ingest(
                &storefront(),
                &batch(&release, vec![event(Uuid::now_v7(), 1, Utc::now(), view())]),
            )
            .await
            .expect_err("a rootless family account is refused")
            .code(),
        "WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED"
    );
    deployment.shutdown().await;
}

/// A bundle injected with a build debug id resolves through the map uploaded
/// under that id alone, whatever path or release the asset is served from;
/// a map whose debugId differs from the declared one is refused on upload.
///
/// # Panics
/// Panics when the upload or mapping outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn debug_id_maps_resolve_by_build_identity() {
    let (deployment, rum, release) = registered().await;
    let debug_id = Uuid::now_v7();
    let error = event(
        Uuid::now_v7(),
        1,
        Utc::now(),
        type_error_in(BTreeMap::from([(ASSET.to_owned(), debug_id)])),
    );
    let event_id = error.event_id;
    rum.ingest(&storefront(), &batch(&release, vec![error]))
        .await
        .expect("ingests");
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let map = MAP.replacen('{', &format!("{{\"debugId\":\"{debug_id}\","), 1);
    let identity = |debug_id: Uuid| RumSourceArtifactIdentity {
        release: "build-only".to_owned(),
        minified_path: None,
        debug_id: Some(debug_id),
    };
    assert_eq!(
        rum.upload_source(
            &storefront(),
            &identity(Uuid::now_v7()),
            map.clone().into_bytes()
        )
        .await
        .expect_err("a debug id the map does not declare is refused")
        .code(),
        "WYRD_RUM_400_INVALID_REQUEST"
    );
    rum.upload_source(&storefront(), &identity(debug_id), map.into_bytes())
        .await
        .expect("debug-id map uploads");

    let detail = rum
        .error(&storefront(), event_id, &now_range())
        .await
        .expect("error reads");
    assert_eq!(detail.mapping.status, RumMappingStatus::Resolved);
    assert_eq!(
        detail.mapping.frames.expect("frames")[0]
            .original
            .as_ref()
            .map(|frame| frame.file.as_str()),
        Some("webpack://src/math.ts")
    );
    deployment.shutdown().await;
}

/// CI uploads a mismatched map, then the right one late: the existing error
/// stays unmatched until the right map arrives, then resolves for a
/// source reader only; an event-only reader learns the status but no
/// original frames; the CI uploader cannot read events or maps; and once the
/// map is deleted the error's mapping is unavailable.
///
/// # Panics
/// Panics when a mapping status, frame, or permission outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn source_maps_resolve_privately_and_late() {
    let (deployment, rum, release) = registered().await;
    let error = event(Uuid::now_v7(), 1, Utc::now(), type_error());
    let event_id = error.event_id;
    rum.ingest(&storefront(), &batch(&release, vec![error]))
        .await
        .expect("ingests");
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let status = |detail: &wyrd_ai::rum::RumErrorDetail| detail.mapping.status;

    let before = rum
        .error(&storefront(), event_id, &now_range())
        .await
        .expect("error reads");
    assert_eq!(status(&before), RumMappingStatus::Unmatched);

    let ci = scoped(&deployment, "rum_ci", &["rum_source:write"]).await;
    let identity = |release: &str, path: &str| RumSourceArtifactIdentity {
        release: release.to_owned(),
        minified_path: Some(path.to_owned()),
        debug_id: None,
    };
    for mismatch in [
        identity("0.0.0-other", "/assets/app.js"),
        identity(&release, "/assets/vendor.js"),
    ] {
        ci.upload_source(&storefront(), &mismatch, MAP.as_bytes().to_vec())
            .await
            .expect("mismatched map uploads");
        assert_eq!(
            status(
                &rum.error(&storefront(), event_id, &now_range())
                    .await
                    .expect("error reads")
            ),
            RumMappingStatus::Unmatched,
            "{mismatch:?} never resolves this error"
        );
    }
    let artifact = ci
        .upload_source(
            &storefront(),
            &identity(&release, "/assets/app.js"),
            MAP.as_bytes().to_vec(),
        )
        .await
        .expect("matching map uploads");

    let resolved = rum
        .error(&storefront(), event_id, &now_range())
        .await
        .expect("error reads");
    assert_eq!(status(&resolved), RumMappingStatus::Resolved);
    assert!(resolved.mapping.source_access);
    let frames = resolved.mapping.frames.clone().expect("frames");
    assert_eq!(
        frames[0].minified,
        RumStackFrame {
            function: Some("add".to_owned()),
            file: ASSET.to_owned(),
            line: 1,
            column: 11,
        },
        "the minified frame is kept"
    );
    assert_eq!(
        frames[0].original,
        Some(RumStackFrame {
            function: Some("add".to_owned()),
            file: "webpack://src/math.ts".to_owned(),
            line: 1,
            column: 1,
        })
    );
    assert_eq!(
        resolved.event.event.body,
        type_error(),
        "the original stack is preserved"
    );
    let body = serde_json::to_string(&resolved).expect("serializes");
    assert!(
        !body.contains("secret source"),
        "source text never leaves the server"
    );

    let viewer = scoped(
        &deployment,
        "rum_viewer",
        &["cards:read", "bifrost_query:read"],
    )
    .await;
    let event_only = viewer
        .error(&storefront(), event_id, &now_range())
        .await
        .expect("an event reader reads the error");
    assert_eq!(status(&event_only), RumMappingStatus::Resolved);
    assert!(!event_only.mapping.source_access);
    assert_eq!(event_only.mapping.frames, None);
    assert_eq!(
        viewer
            .sources(&storefront())
            .await
            .expect_err("an event reader cannot list maps")
            .code(),
        DENIED
    );
    assert_eq!(
        ci.error(&storefront(), event_id, &now_range())
            .await
            .expect_err("the uploader cannot read events")
            .code(),
        DENIED
    );
    assert_eq!(
        ci.sources(&storefront())
            .await
            .expect_err("the uploader cannot read maps")
            .code(),
        DENIED
    );

    let live = rum.sources(&storefront()).await.expect("maps list");
    assert_eq!(live.artifacts.len(), 3);
    ci.delete_source(&storefront(), artifact.artifact_id)
        .await
        .expect("map deletes");
    assert_eq!(
        status(
            &rum.error(&storefront(), event_id, &now_range())
                .await
                .expect("error reads")
        ),
        RumMappingStatus::Unavailable
    );
    assert_eq!(
        rum.sources(&storefront())
            .await
            .expect("maps list")
            .artifacts
            .len(),
        2
    );
    assert_eq!(
        ci.delete_source(&storefront(), artifact.artifact_id)
            .await
            .expect_err("a deleted map is gone")
            .code(),
        "WYRD_RUM_404_NOT_FOUND"
    );
    deployment.shutdown().await;
}

/// A map a bucket lifecycle rule expired under its live index row leaves the
/// retained error readable with an unavailable mapping for source and event
/// readers alike, while a store that cannot answer still fails the read.
///
/// # Panics
/// Panics when the expired map hides the error, a reader sees frames, or a
/// failing store reads as an unavailable map.
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_map_object_leaves_the_error_readable() {
    let (deployment, rum, release) = registered().await;
    let error = event(Uuid::now_v7(), 1, Utc::now(), type_error());
    let event_id = error.event_id;
    rum.ingest(&storefront(), &batch(&release, vec![error]))
        .await
        .expect("ingests");
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let artifact = rum
        .upload_source(
            &storefront(),
            &RumSourceArtifactIdentity {
                release: release.clone(),
                minified_path: Some("/assets/app.js".to_owned()),
                debug_id: None,
            },
            MAP.as_bytes().to_vec(),
        )
        .await
        .expect("map uploads");
    let read = |reader: &Rum| {
        let reader = reader.clone();
        async move { reader.error(&storefront(), event_id, &now_range()).await }
    };
    assert_eq!(
        read(&rum).await.expect("error reads").mapping.status,
        RumMappingStatus::Resolved
    );

    // The bucket's lifecycle rule removes the object; the index row stays.
    let storage = deployment
        .server()
        .local_storage_root()
        .expect("the deployment owns local storage");
    let applications = storage
        .join(deployment.server().data_tenant_id().to_string())
        .join("rum");
    let application = std::fs::read_dir(&applications)
        .expect("the tenant holds RUM objects")
        .next()
        .expect("one application")
        .expect("entry reads")
        .path();
    std::fs::remove_file(application.join(artifact.artifact_id.to_string()))
        .expect("the object expires");
    assert_eq!(
        rum.sources(&storefront())
            .await
            .expect("maps list")
            .artifacts
            .iter()
            .map(|each| each.artifact_id)
            .collect::<Vec<_>>(),
        vec![artifact.artifact_id],
        "the index row is kept"
    );

    let viewer = scoped(
        &deployment,
        "rum_viewer",
        &["cards:read", "bifrost_query:read"],
    )
    .await;
    for (reader, source_access) in [(&rum, true), (&viewer, false)] {
        let detail = read(reader).await.expect("the retained error reads");
        assert_eq!(detail.mapping.status, RumMappingStatus::Unavailable);
        assert_eq!(detail.mapping.source_access, source_access);
        assert_eq!(detail.mapping.frames, None);
        assert_eq!(detail.event.event.body, type_error(), "the stack is kept");
        let body = serde_json::to_string(&detail).expect("serializes");
        assert!(!body.contains("secret source"));
    }

    // A store that cannot answer is not an expired map.
    rum.upload_source(
        &storefront(),
        &RumSourceArtifactIdentity {
            release: release.clone(),
            minified_path: Some("/assets/app.js".to_owned()),
            debug_id: None,
        },
        MAP.as_bytes().to_vec(),
    )
    .await
    .expect("a replacement map uploads");
    let moved = application.with_extension("moved");
    std::fs::rename(&application, &moved).expect("the maps move away");
    std::fs::write(&application, b"not a directory").expect("map storage breaks");
    let failed = read(&rum)
        .await
        .expect_err("a failing store fails the read");
    std::fs::remove_file(&application).expect("broken storage removes");
    std::fs::rename(&moved, &application).expect("map storage restores");
    assert_eq!(
        failed.code(),
        "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
        "{failed}"
    );
    deployment.shutdown().await;
}

/// A browser value only the relayed events carry; platform diagnostics must
/// never hold it.
const MARKER: &str = "zqrumbrowsermarker4471";

/// The `rows` of a populated chart execution.
///
/// # Panics
/// Panics when the outcome is not populated.
fn chart_rows(outcome: &ExecutionOutcome) -> serde_json::Value {
    match outcome {
        ExecutionOutcome::Populated { result } => result["rows"].clone(),
        other => panic!("not populated: {other:?}"),
    }
}

/// A chart over the application's browser events, associated with its
/// Service family, is shared through that family's Card authority and runs
/// as each viewer: a reader with query read sees the counts in the selected
/// Service version, one without query read is denied the data, and one
/// without Card read cannot see the chart. The relayed browser values never
/// reach the platform administrator's server diagnostics.
///
/// # Panics
/// Panics when an execution, a refusal, or a diagnostics read differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn shared_charts_run_as_each_viewer_and_platform_diagnostics_hold_no_browser_data() {
    let started = Utc::now();
    let (deployment, rum, release) =
        registered_with(WyrdTestServer::builder().with_server_trace_self_collection_for_test())
            .await;
    let session = Uuid::now_v7();
    let mut failed = event(session, 2, Utc::now(), type_error());
    if let RumEventBody::Error { error } = &mut failed.body {
        error.message = MARKER.to_owned();
    }
    rum.ingest(
        &storefront(),
        &batch(
            &release,
            vec![event(session, 1, Utc::now(), view()), failed],
        ),
    )
    .await
    .expect("ingests");
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");

    let root = deployment.admin_root().clone();
    let author = Analytics::connect_with(&deployment.admin())
        .await
        .expect("author connects");
    let chart = author
        .create(&CreateAnalyticsAssetRequest {
            place_on_family_dashboard: false,
            title: "browser events by kind".to_owned(),
            description: None,
            definition: AnalyticsDefinition::Chart(ChartDefinition {
                visualization: Visualization::Bar {
                    x: "kind".to_owned(),
                    y: vec!["n".to_owned()],
                },
                unit: Some("events".to_owned()),
                query: ChartQuery::Inline(QueryDefinition {
                    sql: "SELECT kind, count(*) AS n FROM bifrost.rum.events \
                          WHERE application = 'storefront' GROUP BY kind ORDER BY kind"
                        .to_owned(),
                    parameters: Vec::new(),
                }),
            }),
            association: Some(AnalyticsAssociation::ServiceFamily {
                name: root.name.clone(),
            }),
            provenance: None,
        })
        .await
        .expect("the Service chart saves");
    let run = ExecuteAnalyticsRequest {
        target: ExecutionTarget::Asset(AssetRevisionRef {
            id: chart.summary.id,
            revision: chart.revision,
        }),
        selections: ExecutionSelections {
            scope: Some(ServiceScope {
                service_uid: root.uid.clone().expect("root uid"),
            }),
            ..ExecutionSelections::default()
        },
    };
    let counts = json!([["error", 1], ["view", 1]]);
    let authored = author.execute(&run).await.expect("the author runs it");
    assert_eq!(chart_rows(&authored.outcome), counts);

    let viewer = |name: &'static str, permissions: &'static [&'static str]| {
        let deployment = &deployment;
        async move {
            Analytics::connect_with(
                &deployment.client(&deployment.scoped_key(name, permissions).await),
            )
            .await
            .expect("viewer connects")
        }
    };
    let reader = viewer("rum_chart_reader", &["cards:read", "bifrost_query:read"]).await;
    assert_eq!(
        chart_rows(
            &reader
                .execute(&run)
                .await
                .expect("a family reader runs it")
                .outcome
        ),
        counts,
        "the shared chart runs with the reader's own data authority"
    );
    let no_data = viewer("rum_chart_no_query", &["cards:read"]).await;
    let denied = no_data
        .execute(&run)
        .await
        .expect("the chart is visible without query read");
    assert!(
        matches!(&denied.outcome, ExecutionOutcome::Denied { problem } if problem.code == "WYRD_VALA_403_QUERY_FORBIDDEN"),
        "{:?}",
        denied.outcome
    );
    let no_cards = viewer("rum_chart_no_cards", &["bifrost_query:read"]).await;
    assert_eq!(
        no_cards
            .get(&chart.summary.id)
            .await
            .expect_err("Card read governs the Service chart")
            .problem()
            .code,
        "WYRD_ANALYTICS_404_ASSET_NOT_FOUND"
    );

    let server = deployment.server();
    let platform_root = server
        .initialize_platform_root()
        .await
        .expect("platform root initializes");
    let platform = Platform::connect_with(&deployment.client(platform_root.expose_secret()))
        .await
        .expect("platform connects");
    server
        .settle_bifrost_outbox()
        .await
        .expect("diagnostics settle");
    let traces = platform
        .search_traces(&TraceSearchRequest {
            from: Some(started - Duration::minutes(1)),
            limit: Some(200),
            ..TraceSearchRequest::default()
        })
        .await
        .expect("platform traces search")
        .traces;
    assert!(
        !traces.is_empty(),
        "the server collected diagnostics of this story"
    );
    for summary in traces {
        let detail = platform
            .server_trace(&summary.trace_id, None)
            .await
            .expect("trace reads");
        let text = serde_json::to_string(&detail).expect("serializes");
        for browser in [MARKER, &session.to_string()] {
            assert!(
                !text.contains(browser),
                "platform diagnostics hold browser data {browser}: {text}"
            );
        }
    }
    deployment.shutdown().await;
}

/// `report`'s `(bytes, rows, objects)` under `source`.
fn usage_of(report: &UsageReport, source: UsageSource) -> (u64, u64, u64) {
    report
        .totals
        .iter()
        .find(|total| total.source == source)
        .map_or((0, 0, 0), |total| (total.bytes, total.rows, total.objects))
}

/// Accepted browser events are counted once and uploaded source maps are
/// storage, not ingress: a retried batch and a replay of its events under
/// another batch add no stored rows, an uploaded map adds its bytes to
/// standalone storage and nothing to ingress beyond the events, and deleting
/// the map frees that storage.
///
/// # Panics
/// Panics when a usage total or a stored row count differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn accepted_events_and_source_maps_count_once_in_usage() {
    let (deployment, rum, release) = registered().await;
    let server = deployment.server();
    let usage = Usage::connect_with(&deployment.admin())
        .await
        .expect("usage connects");
    let from = Utc::now() - Duration::hours(2);
    let read = || async {
        server.project_usage().await.expect("usage is recorded");
        usage
            .read(&UsageQuery {
                from,
                to: Utc::now(),
                granularity: UsageGranularity::Hour,
            })
            .await
            .expect("usage reads")
    };
    let before = read().await;

    let session = Uuid::now_v7();
    let first = batch(
        &release,
        vec![
            event(session, 1, Utc::now(), view()),
            event(session, 2, Utc::now(), type_error()),
        ],
    );
    rum.ingest(&storefront(), &first).await.expect("ingests");
    rum.ingest(&storefront(), &first)
        .await
        .expect("retry ingests");
    let replayed = rum
        .ingest(
            &storefront(),
            &RumBatch {
                batch_id: Uuid::now_v7(),
                ..first.clone()
            },
        )
        .await
        .expect("replay ingests");
    assert_eq!((replayed.accepted, replayed.duplicates), (0, 2));
    let artifact = rum
        .upload_source(
            &storefront(),
            &RumSourceArtifactIdentity {
                release: release.clone(),
                minified_path: Some("/assets/app.js".to_owned()),
                debug_id: None,
            },
            MAP.as_bytes().to_vec(),
        )
        .await
        .expect("map uploads");
    let after = read().await;

    let map_bytes = u64::try_from(MAP.len()).expect("map length");
    assert_eq!(
        after.storage.standalone_bytes,
        before.storage.standalone_bytes + map_bytes,
        "the uploaded map is stored once as a standalone object"
    );
    assert!(
        after.totals.iter().all(|total| total.objects == 0),
        "the map is not ingress"
    );
    assert!(
        usage_of(&after, UsageSource::OtherManaged).1
            >= usage_of(&before, UsageSource::OtherManaged).1 + 2,
        "the accepted events count as other managed rows"
    );
    let stored: Vec<Stored> = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects")
        .sql_as(
            "SELECT count(*) AS n FROM bifrost.rum.events WHERE session_id = $1",
            &[QueryParam::String(session.to_string())],
        )
        .await
        .expect("events query");
    assert_eq!(
        stored,
        [Stored { n: 2 }],
        "each accepted event is stored once"
    );

    rum.delete_source(&storefront(), artifact.artifact_id)
        .await
        .expect("map deletes");
    let deleted = read().await;
    assert_eq!(
        deleted.storage.standalone_bytes, before.storage.standalone_bytes,
        "deleting the map frees its storage"
    );
    deployment.shutdown().await;
}

/// A stored row count.
#[derive(Debug, PartialEq, Deserialize)]
struct Stored {
    /// Rows.
    n: i64,
}

/// The application listing is one bounded page by name with a truthful
/// continuation: two pages of two cover four applications once, the last
/// page has no continuation, and a page size outside 1..=500 is refused.
///
/// # Panics
/// Panics when a page, its continuation, or a refusal differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn applications_list_in_bounded_pages() {
    let (deployment, rum, _) = registered().await;
    let root = deployment.admin_root().clone();
    for name in ["basket", "catalog", "profile"] {
        rum.put_application(
            &RumApplicationName::new(name).expect("application name"),
            &RumApplicationWrite {
                service: root.name.clone(),
                environments: BTreeSet::from(["production".to_owned()]),
            },
        )
        .await
        .expect("application registers");
    }
    let names = |list: &wyrd_ai::rum::RumApplicationList| {
        list.applications
            .iter()
            .map(|each| each.name.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    let first = rum
        .applications(&RumApplicationPage {
            after: None,
            limit: Some(2),
        })
        .await
        .expect("first page lists");
    assert_eq!(names(&first), ["basket", "catalog"]);
    assert_eq!(
        first.next_after.as_ref().map(RumApplicationName::as_str),
        Some("catalog")
    );
    let last = rum
        .applications(&RumApplicationPage {
            after: first.next_after.clone(),
            limit: Some(2),
        })
        .await
        .expect("second page lists");
    assert_eq!(names(&last), ["profile", "storefront"]);
    assert_eq!(last.next_after, None, "the last page has no continuation");
    for limit in [0, 501] {
        let refused = rum
            .applications(&RumApplicationPage {
                after: None,
                limit: Some(limit),
            })
            .await
            .expect_err("an out-of-range page size is refused");
        assert_eq!(refused.code(), "WYRD_RUM_400_INVALID_REQUEST", "{limit}");
    }
    deployment.shutdown().await;
}

/// More distinct sampling rates than the response carries keep exact view
/// coverage over every rate, list only the lowest
/// [`wyrd_ai::rum::MAX_SAMPLE_RATES`], and say how many rates there are;
/// a one-row limit bounds the resources.
///
/// # Panics
/// Panics when coverage, the rate list, its count, or the row bound differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn performance_bounds_its_rates_and_counts_them_exactly() {
    let (deployment, rum, release) = registered().await;
    let rates: Vec<f64> = (1..=17).map(|step| f64::from(step) * 0.05).collect();
    for rate in &rates {
        let session = Uuid::now_v7();
        let request = RumEventBody::Resource {
            resource: wyrd_ai::rum::RumResource {
                initiator: wyrd_ai::rum::RumInitiator::Fetch,
                method: "GET".to_owned(),
                url: format!("https://shop.example/api/{}", session.simple()),
                status_code: Some(200),
                duration_ms: 10.0,
                outcome: wyrd_ai::rum::RumResourceOutcome::Ok,
                trace_id: None,
                span_id: None,
            },
        };
        let events = vec![
            event(session, 1, Utc::now(), view()),
            event(session, 2, Utc::now(), request),
        ];
        rum.ingest(
            &storefront(),
            &RumBatch {
                sample_rate: *rate,
                ..batch(&release, events)
            },
        )
        .await
        .expect("ingests");
    }
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let summary = rum
        .performance(
            &storefront(),
            &RumRange {
                limit: Some(1),
                ..now_range()
            },
        )
        .await
        .expect("performance reads");
    assert_eq!(summary.sample_rate_count, 17);
    let cap = wyrd_ai::rum::MAX_SAMPLE_RATES as usize;
    assert_eq!(summary.sample_rates.len(), cap);
    for (listed, expected) in summary.sample_rates.iter().zip(&rates[..cap]) {
        assert!((listed - expected).abs() < 1e-9, "{listed} != {expected}");
    }
    for vital in &summary.vitals {
        assert_eq!((vital.total_views, vital.supported_views), (17, 17));
    }
    assert_eq!(summary.resources.len(), 1, "the row limit bounds resources");
    deployment.shutdown().await;
}

/// One error read over a twenty-frame stack, after its map was replaced,
/// matches source maps in exactly one statement and resolves the SYSTEM
/// reader once; a Performance read resolves it once too, for its one
/// execution.
///
/// # Panics
/// Panics when a read fails, the stack does not resolve, or a handler runs
/// other than one artifact match or one SYSTEM lookup.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn an_error_read_matches_maps_once_and_resolves_the_reader_once() {
    let statements = wyrd_testing::StatementCapture::installed(&["get_error", "get_performance"]);
    let (deployment, rum, release) = registered().await;
    let frames = format!("\n    at add ({ASSET}:1:11)").repeat(20);
    let error = event(
        Uuid::now_v7(),
        1,
        Utc::now(),
        RumEventBody::Error {
            error: RumError {
                source: RumErrorSource::Error,
                error_type: "TypeError".to_owned(),
                message: "b is undefined".to_owned(),
                stack: Some(format!("TypeError: b is undefined{frames}")),
                debug_ids: BTreeMap::new(),
            },
        },
    );
    let event_id = error.event_id;
    rum.ingest(&storefront(), &batch(&release, vec![error]))
        .await
        .expect("ingests");
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    for _ in 0..2 {
        rum.upload_source(
            &storefront(),
            &RumSourceArtifactIdentity {
                release: release.clone(),
                minified_path: Some("/assets/app.js".to_owned()),
                debug_id: None,
            },
            MAP.as_bytes().to_vec(),
        )
        .await
        .expect("map uploads");
    }
    let count = |run: &[(String, String)], table: &str| {
        run.iter().filter(|(_, sql)| sql.contains(table)).count()
    };

    statements.take();
    let detail = rum
        .error(&storefront(), event_id, &now_range())
        .await
        .expect("error reads");
    let run = statements.take();
    assert_eq!(detail.mapping.status, RumMappingStatus::Resolved);
    assert_eq!(detail.mapping.frames.map(|frames| frames.len()), Some(20));
    assert_eq!(
        count(&run, "wyrd.rum_source_artifacts"),
        1,
        "one artifact match: {run:?}"
    );
    assert_eq!(
        count(&run, "wyrd.auth_service_accounts"),
        1,
        "one SYSTEM lookup: {run:?}"
    );

    rum.performance(&storefront(), &now_range())
        .await
        .expect("performance reads");
    let run = statements.take();
    assert_eq!(
        count(&run, "wyrd.auth_service_accounts"),
        1,
        "one SYSTEM lookup for one execution: {run:?}"
    );
    deployment.shutdown().await;
}

/// An initial session deep link through the composed explorer read returns
/// the selector page, the application, the sessions view and the open
/// timeline from exactly one application-table statement.
///
/// # Panics
/// Panics when the read fails, a section is missing, or the handler runs
/// other than one application statement.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_deep_link_reads_its_application_once() {
    let statements = wyrd_testing::StatementCapture::installed(&["get_explorer"]);
    let (deployment, rum, release) = registered().await;
    let session = Uuid::now_v7();
    rum.ingest(
        &storefront(),
        &batch(&release, vec![event(session, 1, Utc::now(), view())]),
    )
    .await
    .expect("ingests");
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let token = deployment
        .admin()
        .access_token()
        .await
        .expect("access token mints");
    let range = now_range();
    let url = format!(
        "{}/v1/rum/explorer",
        deployment
            .server()
            .base_url()
            .expect("bound server has a URL")
    );

    statements.take();
    let explorer: serde_json::Value = reqwest::Client::new()
        .get(url)
        .header("X-Wyrd-Access-Token", format!("Bearer {}", token.expose()))
        .query(&[
            ("app", "storefront".to_owned()),
            ("from", range.from.to_rfc3339()),
            ("to", range.to.to_rfc3339()),
            ("tab", "sessions".to_owned()),
            ("session", session.to_string()),
            ("applications", "true".to_owned()),
        ])
        .send()
        .await
        .expect("the explorer answers")
        .error_for_status()
        .expect("the explorer reads")
        .json()
        .await
        .expect("an explorer body");
    let run = statements.take_touching(&["wyrd.rum_applications"]);
    assert_eq!(explorer["problems"], json!([]), "{explorer}");
    assert_eq!(explorer["application"]["name"], "storefront");
    assert_eq!(
        explorer["applications"]["applications"][0]["name"],
        "storefront"
    );
    assert_eq!(
        explorer["sessions"]["sessions"][0]["session_id"],
        session.to_string()
    );
    assert_eq!(
        explorer["timeline"]["events"].as_array().map(Vec::len),
        Some(1),
        "{explorer}"
    );
    assert_eq!(run.len(), 1, "one application statement: {run:?}");
    deployment.shutdown().await;
}
