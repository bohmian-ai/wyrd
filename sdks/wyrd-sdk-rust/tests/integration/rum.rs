//! A team registers a browser application against its Service, the browser
//! relay sends event batches that land once with server-stamped context, and
//! CI uploads private source maps that resolve minified error stacks only for
//! callers who may read source.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use uuid::Uuid;
use wyrd_ai::bifrost::{BifrostOptions, QueryParam};
use wyrd_ai::rum::{
    RumApplicationName, RumApplicationWrite, RumBatch, RumError, RumErrorSource, RumEvent,
    RumEventBody, RumLoadingType, RumMappingStatus, RumRange, RumSdk, RumSourceArtifactIdentity,
    RumStackFrame, RumView, RumVitalSupport,
};
use wyrd_ai::{Bifrost, Rum};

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
    let deployment = Deployment::start().await;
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
    let stamped: Vec<Stamped> =
        Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
            .await
            .expect("Bifrost connects")
            .sql_as(
                "SELECT application_id, subject_card_uid, release, count(*) AS n \
             FROM bifrost.rum.events WHERE session_id = $1 \
             GROUP BY application_id, subject_card_uid, release",
                &[QueryParam::String(session.to_string())],
            )
            .await
            .expect("events query");
    assert_eq!(
        stamped,
        [Stamped {
            application_id: application.application_id.to_string(),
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
            .applications()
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
