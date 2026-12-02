//! A team registers a browser application against its Service, the browser
//! relay sends event batches that land once with server-stamped context, and
//! CI uploads private source maps that resolve minified error stacks only for
//! callers who may read source. The events feed shared Service charts run as
//! each viewer and usage accounting, and never platform diagnostics.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, SecondsFormat, SubsecRound as _, Utc};
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde::de::DeserializeOwned;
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
    RumErrorDetail, RumErrorGroupList, RumErrorSource, RumEvent, RumEventBody, RumExplorer,
    RumInitiator, RumLoadingType, RumMappingStatus, RumPageSummary, RumPerformance, RumResource,
    RumResourceOutcome, RumSampling, RumSdk, RumSessionList, RumSessionTimeline,
    RumSourceArtifactIdentity, RumStackFrame, RumView, RumVital, RumVitalName, RumVitalPoint,
    RumVitalSummary, RumVitalSupport, RumVitalUnit,
};
use wyrd_ai::usage::{UsageGranularity, UsageQuery, UsageReport, UsageSource};
use wyrd_ai::{Analytics, Bifrost, Platform, Rum, Usage, WyrdClient};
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

/// The absolute ingestion-time window around now that every story's reads
/// cover, as `from`/`to` query parameters; a story paging through one read
/// keeps one window, since a cursor continues only the window it came from.
fn now_range() -> Vec<(&'static str, String)> {
    let instant = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Micros, true);
    vec![
        ("from", instant(Utc::now() - Duration::hours(1))),
        ("to", instant(Utc::now() + Duration::hours(1))),
    ]
}

/// One caller's HTTP reader of collected browser events: the surface the
/// Wyrd UI explores them through, since the SDKs carry no exploration reads.
#[derive(Clone)]
struct Reader {
    /// The HTTP client.
    http: reqwest::Client,
    /// The server's base URL.
    base: String,
    /// The caller's access token.
    token: String,
}

impl Reader {
    /// The reader acting as `client`'s caller.
    ///
    /// # Panics
    /// Panics when the access token cannot mint.
    async fn of(deployment: &Deployment, client: &WyrdClient) -> Self {
        let token = client.access_token().await.expect("access token mints");
        Self {
            http: reqwest::Client::new(),
            base: deployment
                .server()
                .base_url()
                .expect("bound server has a URL")
                .to_owned(),
            token: token.expose().to_owned(),
        }
    }

    /// `GET /v1/rum{path}` with `query`, decoded as `T`, or the refusal's
    /// stable error code.
    ///
    /// # Errors
    /// Returns the problem `code` of a refused read.
    ///
    /// # Panics
    /// Panics when the server cannot be reached or answers other JSON.
    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, String> {
        let response = self
            .http
            .get(format!("{}/v1/rum{path}", self.base))
            .header("X-Wyrd-Access-Token", format!("Bearer {}", self.token))
            .query(query)
            .send()
            .await
            .expect("the server answers");
        let ok = response.status().is_success();
        let body: serde_json::Value = response.json().await.expect("a JSON body");
        if ok {
            Ok(serde_json::from_value(body).expect("the documented body"))
        } else {
            Err(body["code"].as_str().unwrap_or_default().to_owned())
        }
    }

    /// `application`'s error `event_id` received in `range`.
    ///
    /// # Errors
    /// Returns the refusal's stable error code.
    async fn error(
        &self,
        application: &RumApplicationName,
        event_id: Uuid,
        range: &[(&str, String)],
    ) -> Result<RumErrorDetail, String> {
        self.get(
            &format!("/applications/{}/errors/{event_id}", application.as_str()),
            range,
        )
        .await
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

/// The RUM handle and HTTP reader of a principal holding exactly
/// `permissions`.
///
/// # Panics
/// Panics when the principal cannot bootstrap or the handle cannot connect.
async fn scoped(deployment: &Deployment, name: &str, permissions: &[&str]) -> (Rum, Reader) {
    let key = deployment.scoped_key(name, permissions).await;
    let client = deployment.client(&key);
    let rum = Rum::connect_with(&client).await.expect("handle connects");
    (rum, Reader::of(deployment, &client).await)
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

    let reader = Reader::of(&deployment, &deployment.admin()).await;
    let timeline: RumSessionTimeline = reader
        .get(
            &format!("/applications/storefront/sessions/{session}"),
            &now_range(),
        )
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
    let sessions: RumSessionList = reader
        .get("/applications/storefront/sessions", &now_range())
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
    let errors: RumErrorGroupList = reader
        .get("/applications/storefront/errors", &now_range())
        .await
        .expect("errors read");
    assert_eq!(errors.groups.len(), 1);
    assert_eq!(
        (
            errors.groups[0].occurrences,
            errors.groups[0].sessions_estimate
        ),
        (1, 1)
    );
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

    let (viewer, _) = scoped(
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
    let reader = Reader::of(&deployment, &deployment.admin()).await;
    assert!(
        reader
            .get::<RumSessionList>("/applications/storefront/sessions", &now_range())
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

    let detail = Reader::of(&deployment, &deployment.admin())
        .await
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
    let status = |detail: &RumErrorDetail| detail.mapping.status;
    let reader = Reader::of(&deployment, &deployment.admin()).await;

    let before = reader
        .error(&storefront(), event_id, &now_range())
        .await
        .expect("error reads");
    assert_eq!(status(&before), RumMappingStatus::Unmatched);

    let (ci, ci_reader) = scoped(&deployment, "rum_ci", &["rum_source:write"]).await;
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
                &reader
                    .error(&storefront(), event_id, &now_range())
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

    let resolved = reader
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

    let (viewer, viewer_reader) = scoped(
        &deployment,
        "rum_viewer",
        &["cards:read", "bifrost_query:read"],
    )
    .await;
    let event_only = viewer_reader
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
        ci_reader
            .error(&storefront(), event_id, &now_range())
            .await
            .expect_err("the uploader cannot read events"),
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
            &reader
                .error(&storefront(), event_id, &now_range())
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
    let admin = Reader::of(&deployment, &deployment.admin()).await;
    let read = |reader: &Reader| {
        let reader = reader.clone();
        async move { reader.error(&storefront(), event_id, &now_range()).await }
    };
    assert_eq!(
        read(&admin).await.expect("error reads").mapping.status,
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

    let (_, viewer) = scoped(
        &deployment,
        "rum_viewer",
        &["cards:read", "bifrost_query:read"],
    )
    .await;
    for (reader, source_access) in [(&admin, true), (&viewer, false)] {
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
    let failed = read(&admin)
        .await
        .expect_err("a failing store fails the read");
    std::fs::remove_file(&application).expect("broken storage removes");
    std::fs::rename(&moved, &application).expect("map storage restores");
    assert_eq!(failed, "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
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
        family: false,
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

/// `event` inside view `view_id`.
fn in_view(view_id: Uuid, event: RumEvent) -> RumEvent {
    RumEvent {
        view_id: Some(view_id),
        ..event
    }
}

/// A route-change view of `name`.
fn view_of(name: &str) -> RumEventBody {
    RumEventBody::View {
        view: RumView {
            name: name.to_owned(),
            ..match view() {
                RumEventBody::View { view } => view,
                _ => unreachable!("view() is a view"),
            }
        },
    }
}

/// A `name` sample of `value`.
fn vital(name: RumVitalName, value: f64) -> RumEventBody {
    RumEventBody::Vital {
        vital: RumVital {
            name,
            value,
            unit: if name == RumVitalName::Cls {
                RumVitalUnit::Unitless
            } else {
                RumVitalUnit::Ms
            },
            metric_id: format!("{}-{value}", name.as_str()),
        },
    }
}

/// A `GET` of `url` that took `duration_ms` and answered `status`.
fn request(url: &str, status: u16, duration_ms: f64) -> RumEventBody {
    RumEventBody::Resource {
        resource: RumResource {
            initiator: RumInitiator::Fetch,
            method: "GET".to_owned(),
            url: url.to_owned(),
            status_code: Some(status),
            duration_ms,
            outcome: RumResourceOutcome::Ok,
            trace_id: None,
            span_id: None,
        },
    }
}

/// The summary of `name` among `vitals`.
///
/// # Panics
/// Panics when `name` is missing.
fn tile(vitals: &[RumVitalSummary], name: RumVitalName) -> &RumVitalSummary {
    vitals
        .iter()
        .find(|each| each.name == name)
        .expect("every vital has a tile")
}

/// Performance reads each view's latest vital sample in seven sections
/// whose Bifrost statement count does not grow with the data: tiles count
/// measured views with an Unknown p75 for an unmeasured vital and a valid
/// CLS of zero; slow pages keep their own view cohort and a fixed ten-row
/// preview; slow requests rate failures; the sampling notice spans the
/// lowest and highest rate; and one failed section leaves its siblings.
///
/// # Panics
/// Panics when a section, cohort, bound, statement count or failure
/// outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn performance_reads_seven_sections_from_each_views_latest_vitals() {
    let (deployment, rum, release) = registered().await;
    let root = deployment.admin_root().clone();
    let basket = RumApplicationName::new("basket").expect("application name");
    rum.put_application(
        &basket,
        &RumApplicationWrite {
            service: root.name.clone(),
            environments: BTreeSet::from(["production".to_owned()]),
        },
    )
    .await
    .expect("application registers");
    let session = Uuid::now_v7();
    let at = Utc::now();
    let later = at + Duration::seconds(1);
    let (checkout, home, unseen) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let mut events = vec![
        in_view(checkout, event(session, 1, at, view_of("/checkout"))),
        in_view(
            checkout,
            event(session, 2, at, vital(RumVitalName::Lcp, 300.0)),
        ),
        in_view(
            checkout,
            event(session, 3, at, vital(RumVitalName::Cls, 0.0)),
        ),
        in_view(home, event(session, 4, at, view_of("/home"))),
        in_view(home, event(session, 5, at, vital(RumVitalName::Lcp, 900.0))),
        in_view(
            home,
            event(session, 6, later, vital(RumVitalName::Lcp, 100.0)),
        ),
        // A view whose start fell outside the read still counts in the tiles.
        in_view(
            unseen,
            event(session, 7, at, vital(RumVitalName::Lcp, 500.0)),
        ),
        event(
            session,
            8,
            at,
            request("https://shop.example/api/flaky", 200, 1000.0),
        ),
        event(
            session,
            9,
            at,
            request("https://shop.example/api/flaky", 503, 1000.0),
        ),
    ];
    for page in 0..11_u32 {
        events.push(in_view(
            Uuid::now_v7(),
            event(
                session,
                10 + u64::from(page),
                at,
                view_of(&format!("/p{page:02}")),
            ),
        ));
        events.push(event(
            session,
            30 + u64::from(page),
            at,
            request(
                &format!("https://shop.example/api/{page:02}"),
                200,
                10.0 * f64::from(page + 1),
            ),
        ));
    }
    rum.ingest(
        &storefront(),
        &RumBatch {
            sample_rate: 0.25,
            ..batch(&release, events)
        },
    )
    .await
    .expect("ingests");
    for application in [&storefront(), &basket] {
        rum.ingest(
            application,
            &batch(
                &release,
                vec![event(Uuid::now_v7(), 1, at, view_of("/home"))],
            ),
        )
        .await
        .expect("ingests");
    }
    let server = deployment.server();
    server.flush_bifrost().await.expect("rows publish");
    let reader = Reader::of(&deployment, &deployment.admin()).await;
    let range = now_range();
    let read = |application: &'static str| {
        let (reader, range) = (reader.clone(), range.clone());
        async move {
            let before = server.bifrost_read_decision_count().await.expect("counts");
            let performance: RumPerformance = reader
                .get(&format!("/applications/{application}/performance"), &range)
                .await
                .expect("performance reads");
            let reads = server.bifrost_read_decision_count().await.expect("counts") - before;
            (performance, reads)
        }
    };

    let (small, reads) = read("basket").await;
    assert_eq!(reads, 7, "seven section statements for one event");
    assert!(small.problems.is_empty(), "{:?}", small.problems);
    for name in RumVitalName::ALL {
        let unknown = tile(small.vitals.as_deref().expect("vitals"), name);
        assert_eq!((unknown.measured_views, unknown.p75), (0, None), "{name:?}");
    }
    assert_eq!(
        small.sampling,
        Some(RumSampling {
            min_sample_rate: Some(0.5),
            max_sample_rate: Some(0.5),
        })
    );

    let (performance, reads) = read("storefront").await;
    assert_eq!(reads, 7, "seven section statements for forty events");
    assert!(
        performance.problems.is_empty(),
        "{:?}",
        performance.problems
    );
    let vitals = performance.vitals.as_deref().expect("vitals");
    let lcp = tile(vitals, RumVitalName::Lcp);
    assert_eq!((lcp.unit, lcp.measured_views), (RumVitalUnit::Ms, 3));
    let p75 = lcp.p75.expect("measured LCP has a p75");
    assert!((100.0..=500.0).contains(&p75), "{p75}: 900 was superseded");
    let inp = tile(vitals, RumVitalName::Inp);
    assert_eq!(
        (inp.unit, inp.measured_views, inp.p75),
        (RumVitalUnit::Ms, 0, None)
    );
    let cls = tile(vitals, RumVitalName::Cls);
    assert_eq!(
        (cls.unit, cls.measured_views, cls.p75),
        (RumVitalUnit::Unitless, 1, Some(0.0)),
        "a CLS of zero is measured, not Unknown"
    );
    let measured = |trend: &Option<Vec<RumVitalPoint>>| {
        trend
            .as_deref()
            .expect("trend")
            .iter()
            .map(|point| point.measured_views)
            .sum::<u64>()
    };
    assert_eq!(measured(&performance.lcp_trend), 3);
    assert_eq!(measured(&performance.inp_trend), 0);
    assert_eq!(measured(&performance.cls_trend), 1);

    let pages = performance.pages.as_deref().expect("pages");
    assert_eq!(pages.len(), 10, "a fixed ten-row preview of fourteen pages");
    assert_eq!(
        pages[..2],
        [
            RumPageSummary {
                page: "/checkout".to_owned(),
                views: 1,
                lcp_views: 1,
                inp_views: 0,
                cls_views: 1,
                lcp_p75_ms: Some(300.0),
                inp_p75_ms: None,
                cls_p75: Some(0.0),
            },
            RumPageSummary {
                page: "/home".to_owned(),
                views: 2,
                lcp_views: 1,
                inp_views: 0,
                cls_views: 0,
                lcp_p75_ms: Some(100.0),
                inp_p75_ms: None,
                cls_p75: None,
            },
        ],
        "each view's latest LCP, slowest page first"
    );
    assert_eq!(
        pages.iter().map(|page| page.lcp_views).sum::<u64>(),
        2,
        "slow pages count only views that started in range; the tile counts 3"
    );

    let resources = performance.resources.as_deref().expect("resources");
    assert_eq!(
        resources.len(),
        10,
        "a fixed ten-row preview of twelve requests"
    );
    let flaky = &resources[0];
    assert_eq!(
        (flaky.url.as_str(), flaky.requests, flaky.failures),
        ("https://shop.example/api/flaky", 2, 1)
    );
    assert!((flaky.failure_percent - 50.0).abs() < 1e-9);
    assert_eq!(
        performance.sampling,
        Some(RumSampling {
            min_sample_rate: Some(0.25),
            max_sample_rate: Some(0.5),
        })
    );

    server.fail_next_query_after_schema();
    let partial: RumPerformance = reader
        .get("/applications/storefront/performance", &range)
        .await
        .expect("a section failure still reads");
    assert_eq!(partial.problems.len(), 1, "one section fails: {partial:?}");
    let present = [
        partial.vitals.is_some(),
        partial.lcp_trend.is_some(),
        partial.inp_trend.is_some(),
        partial.cls_trend.is_some(),
        partial.pages.is_some(),
        partial.resources.is_some(),
        partial.sampling.is_some(),
    ];
    assert_eq!(
        present.iter().filter(|present| **present).count(),
        6,
        "the failed section's siblings stay: {partial:?}"
    );
    deployment.shutdown().await;
}

/// One error read over a twenty-frame stack, after its map was replaced,
/// matches source maps in exactly one statement and resolves the SYSTEM
/// reader once; a Performance read resolves it once too, across its seven
/// section statements.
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

    let reader = Reader::of(&deployment, &deployment.admin()).await;
    statements.take();
    let detail = reader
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

    let performance: RumPerformance = reader
        .get("/applications/storefront/performance", &now_range())
        .await
        .expect("performance reads");
    let run = statements.take();
    assert!(
        performance.problems.is_empty(),
        "{:?}",
        performance.problems
    );
    assert_eq!(
        count(&run, "wyrd.auth_service_accounts"),
        1,
        "one SYSTEM lookup for seven statements: {run:?}"
    );
    deployment.shutdown().await;
}

/// An initial session deep link through the composed explorer read returns
/// the selector page, the application, the sessions view and the open
/// timeline from exactly one application-table statement and two Bifrost
/// statements.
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
    let (from, to) = (range[0].1.clone(), range[1].1.clone());
    let url = format!(
        "{}/v1/rum/explorer",
        deployment
            .server()
            .base_url()
            .expect("bound server has a URL")
    );

    statements.take();
    let before = deployment
        .server()
        .bifrost_read_decision_count()
        .await
        .expect("counts");
    let explorer: serde_json::Value = reqwest::Client::new()
        .get(url)
        .header("X-Wyrd-Access-Token", format!("Bearer {}", token.expose()))
        .query(&[
            ("app", "storefront".to_owned()),
            ("from", from),
            ("to", to),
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
    let reads = deployment
        .server()
        .bifrost_read_decision_count()
        .await
        .expect("counts")
        - before;
    assert_eq!(reads, 2, "the sessions list and the open timeline");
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

/// An error of exact `error_type` and `message`.
fn error_of(error_type: &str, message: &str) -> RumEventBody {
    RumEventBody::Error {
        error: RumError {
            source: RumErrorSource::Error,
            error_type: error_type.to_owned(),
            message: message.to_owned(),
            stack: None,
            debug_ids: BTreeMap::new(),
        },
    }
}

/// `query` with the `extra` parameters appended.
fn with(
    query: &[(&'static str, String)],
    extra: &[(&'static str, &str)],
) -> Vec<(&'static str, String)> {
    query
        .iter()
        .cloned()
        .chain(extra.iter().map(|(key, value)| (*key, (*value).to_owned())))
        .collect()
}

/// Sessions, a selected timeline, error groups and a group's occurrences
/// each read fifty rows and continue with a cursor bound to their own read:
/// a session's summary carries its latest event's release and environment and its
/// observed first and last event, a page filter selects whole sessions,
/// groups split exact type and message pairs with an estimated session
/// count, and a direct link costs its sections' statements whatever the
/// row count.
///
/// # Panics
/// Panics when a page, continuation, summary, filter, group, refusal or
/// statement count differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn collected_events_read_in_bounded_pages_over_http() {
    let (deployment, rum, _) = registered().await;
    let root = deployment.admin_root().clone();
    rum.put_application(
        &storefront(),
        &RumApplicationWrite {
            service: root.name.clone(),
            environments: BTreeSet::from(["production".to_owned(), "canary".to_owned()]),
        },
    )
    .await
    .expect("canary registers");
    // The latest release, 1.10.0, sorts lexically below the earlier 1.9.0.
    let (earlier_release, latest_release) = ("1.9.0", "1.10.0");
    let cards = deployment.cards().await;
    let dir = tempfile::tempdir().expect("card directory creates");
    for version in [earlier_release, latest_release] {
        let path = dir.path().join(format!("service-{version}.yaml"));
        std::fs::write(
            &path,
            format!(
                "apiVersion: wyrd/v1\nkind: Service\nmetadata:\n  name: {}\n  version: {version}\nspec:\n  components: []\n",
                root.name
            ),
        )
        .expect("card writes");
        cards
            .declare_from_path(&path)
            .await
            .expect("release registers");
    }
    let at = Utc::now().trunc_subsecs(6);
    let earlier = at - Duration::minutes(10);
    let (focus, long) = (Uuid::now_v7(), Uuid::now_v7());
    let mut events = vec![
        event(focus, 1, at, view_of("/checkout")),
        event(
            focus,
            2,
            at,
            request("https://shop.example/api/cart", 200, 5.0),
        ),
        event(focus, 3, at, error_of("TypeError", "b is undefined")),
        event(long, 1, earlier, view_of("/home")),
    ];
    for sequence in 2..=52 {
        events.push(event(
            long,
            sequence,
            earlier,
            error_of("TypeError", "b is undefined"),
        ));
    }
    events.push(event(
        long,
        53,
        earlier,
        error_of("RangeError", "b is undefined"),
    ));
    for each in 0..50 {
        let session = Uuid::now_v7();
        events.push(event(session, 1, earlier, view_of("/home")));
        events.push(event(
            session,
            2,
            earlier,
            error_of("Error", &format!("boom {each:02}")),
        ));
    }
    rum.ingest(&storefront(), &batch(earlier_release, events))
        .await
        .expect("ingests");
    let last = at + Duration::seconds(1);
    rum.ingest(
        &storefront(),
        &RumBatch {
            environment: "canary".to_owned(),
            ..batch(
                latest_release,
                vec![event(focus, 4, last, view_of("/home"))],
            )
        },
    )
    .await
    .expect("ingests");
    let server = deployment.server();
    server.flush_bifrost().await.expect("rows publish");
    let reader = Reader::of(&deployment, &deployment.admin()).await;
    let range = now_range();
    let refused = "WYRD_RUM_400_INVALID_REQUEST";

    // Sessions: 52, latest first, read 51 show 50.
    let first: RumSessionList = reader
        .get("/applications/storefront/sessions", &range)
        .await
        .expect("sessions read");
    assert_eq!(first.sessions.len(), 50);
    let summary = &first.sessions[0];
    assert_eq!(summary.session_id, focus);
    assert_eq!(
        summary.environment, "canary",
        "the latest event's environment, not the lexical maximum"
    );
    assert_eq!(
        summary.release, latest_release,
        "the latest event's release, not the lexical maximum"
    );
    assert_eq!(
        (summary.first_seen, summary.last_seen),
        (at, last),
        "first and last seen are the observed events"
    );
    assert_eq!((summary.views, summary.errors, summary.events), (2, 1, 4));
    let cursor = first.next_cursor.clone().expect("a 52nd session continues");
    let rest: RumSessionList = reader
        .get(
            "/applications/storefront/sessions",
            &with(&range, &[("cursor", &cursor)]),
        )
        .await
        .expect("the next page reads");
    assert_eq!(rest.sessions.len(), 2);
    assert_eq!(rest.next_cursor, None);
    let seen = first
        .sessions
        .iter()
        .chain(&rest.sessions)
        .map(|each| each.session_id)
        .collect::<BTreeSet<_>>();
    assert_eq!(seen.len(), 52, "no session repeats across pages");
    for (case, query) in [
        ("another window", with(&now_range(), &[("cursor", &cursor)])),
        (
            "another filter",
            with(&range, &[("cursor", &cursor), ("page", "/checkout")]),
        ),
        ("a forged cursor", with(&range, &[("cursor", "e30")])),
        ("a removed limit", with(&range, &[("limit", "5")])),
    ] {
        assert_eq!(
            reader
                .get::<RumSessionList>("/applications/storefront/sessions", &query)
                .await
                .expect_err(case),
            refused,
            "{case}"
        );
    }

    // A page filter selects whole sessions.
    let filtered: RumSessionList = reader
        .get(
            "/applications/storefront/sessions",
            &with(&range, &[("page", "/checkout")]),
        )
        .await
        .expect("filtered sessions read");
    assert_eq!(
        filtered
            .sessions
            .iter()
            .map(|each| (each.session_id, each.views, each.events))
            .collect::<Vec<_>>(),
        [(focus, 2, 4)],
        "the filter keeps every event kind of a matching session"
    );

    // A 53-event timeline in sequence order.
    let timeline: RumSessionTimeline = reader
        .get(&format!("/applications/storefront/sessions/{long}"), &range)
        .await
        .expect("timeline reads");
    assert_eq!(timeline.events.len(), 50);
    let cursor = timeline.next_cursor.expect("the timeline continues");
    let tail: RumSessionTimeline = reader
        .get(
            &format!("/applications/storefront/sessions/{long}"),
            &with(&range, &[("cursor", &cursor)]),
        )
        .await
        .expect("the timeline continues");
    assert_eq!(
        timeline
            .events
            .iter()
            .chain(&tail.events)
            .map(|stored| stored.event.sequence)
            .collect::<Vec<_>>(),
        (1..=53).collect::<Vec<_>>()
    );
    assert_eq!(tail.next_cursor, None);
    assert_eq!(
        reader
            .get::<RumSessionTimeline>(
                &format!("/applications/storefront/sessions/{focus}"),
                &with(&range, &[("cursor", &cursor)]),
            )
            .await
            .expect_err("another session's cursor"),
        refused
    );

    // 52 groups of exact type and message.
    let groups: RumErrorGroupList = reader
        .get("/applications/storefront/errors", &range)
        .await
        .expect("groups read");
    assert_eq!(groups.groups.len(), 50);
    let top = &groups.groups[0];
    assert_eq!(
        (
            top.error_type.as_str(),
            top.message.as_str(),
            top.occurrences
        ),
        ("TypeError", "b is undefined", 52)
    );
    assert_eq!(top.sessions_estimate, 2, "an approximate distinct count");
    let cursor = groups.next_cursor.expect("groups continue");
    let more: RumErrorGroupList = reader
        .get(
            "/applications/storefront/errors",
            &with(&range, &[("cursor", &cursor)]),
        )
        .await
        .expect("groups continue");
    assert_eq!(more.groups.len(), 2);
    assert_eq!(more.next_cursor, None);
    assert!(
        groups.groups.iter().chain(&more.groups).any(|group| (
            group.error_type.as_str(),
            group.message.as_str(),
            group.occurrences
        ) == (
            "RangeError",
            "b is undefined",
            1
        )),
        "the same message of another type is its own group"
    );

    // A direct link to an occurrence of the top group, at 52 occurrences.
    let explorer = |extra: &[(&'static str, &str)]| {
        let (reader, query) = (reader.clone(), with(&range, extra));
        async move {
            let before = server.bifrost_read_decision_count().await.expect("counts");
            let read = reader.get::<RumExplorer>("/explorer", &query).await;
            let reads = server.bifrost_read_decision_count().await.expect("counts") - before;
            (read.expect("the explorer reads"), reads)
        }
    };
    let group = [
        ("app", "storefront"),
        ("tab", "errors"),
        ("error_type", "TypeError"),
        ("message", "b is undefined"),
    ];
    let (opened, reads) = explorer(&group).await;
    assert!(opened.problems.is_empty(), "{:?}", opened.problems);
    assert_eq!(reads, 2, "the groups and the occurrences");
    let occurrences = opened.occurrences.expect("occurrences");
    assert_eq!(occurrences.occurrences.len(), 50);
    let cursor = occurrences.next_cursor.expect("occurrences continue");
    let selected = occurrences.occurrences[0].event_id;
    let event = selected.to_string();
    let (direct, reads) = explorer(
        &[
            &group[..],
            &[
                ("occurrence_cursor", cursor.as_str()),
                ("error", event.as_str()),
            ],
        ]
        .concat(),
    )
    .await;
    assert!(direct.problems.is_empty(), "{:?}", direct.problems);
    assert_eq!(reads, 3, "groups, occurrences and the selected error");
    assert_eq!(
        direct.occurrences.expect("occurrences").occurrences.len(),
        2
    );
    assert_eq!(
        direct
            .error
            .expect("the selected error")
            .event
            .event
            .event_id,
        selected,
        "the selected error is exactly the opened occurrence"
    );
    let (sessions, reads) = explorer(&[
        ("app", "storefront"),
        ("tab", "sessions"),
        ("session", &long.to_string()),
    ])
    .await;
    assert_eq!(
        reads, 2,
        "the sessions list and the open timeline at 53 events"
    );
    assert_eq!(sessions.timeline.expect("timeline").events.len(), 50);
    assert_eq!(
        reader
            .get::<RumExplorer>(
                "/explorer",
                &with(
                    &range,
                    &[
                        ("app", "storefront"),
                        ("tab", "errors"),
                        ("error_type", "TypeError"),
                    ],
                ),
            )
            .await
            .expect_err("a type without its message"),
        refused
    );
    deployment.shutdown().await;
}
