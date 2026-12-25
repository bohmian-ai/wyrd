//! Real client-to-server storage journeys.
//!
//! Every round trip uses a bound `WyrdTestServer`, `WyrdClient`, and
//! `WyrdStorageClient`. The registry/server path mints the plan, the storage
//! client performs all provider transfer details, and the same client streams
//! the bytes back with digest/size verification.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use wyrd_client::WyrdClient;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::config::ClientConfig;
use wyrd_client::storage::WyrdStorageClient;
use wyrd_client::transport::HttpTransport;
use wyrd_client::transport::config::HttpConfig;
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_server_foundation::ServerTarget;
use wyrd_server_registry::storage::inventory::ObjectInventory;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::registry::{CardUploadEntry, DeclareCardResponse};
use wyrd_spec::storage::{
    DownloadInitRequest, DownloadInitResponse, StorageBackendKind, UploadInitRequest,
    UploadInitResponse, UploadPlan,
};
use wyrd_spec::verification::execution::{EvidenceFile, EvidencePlanRequest, EvidencePlanResponse};
use wyrd_storage::{BackendConfig, StorageSettings, settings};
use wyrd_testing::WyrdTestServer;

/// Card identity the refusal journey names; it is refused before the Card is resolved.
const FIXED_CARD_UID: &str = "018f0000-0000-7000-8000-000000000001";
/// Payload size below [`LOW_THRESHOLD_BYTES`], so plans are a single PUT.
const SINGLE_PUT_PAYLOAD_BYTES: usize = 512 * 1024;
/// Cloud payload size: above [`LOW_THRESHOLD_BYTES`], so cloud plans are multipart.
const MULTIPART_PAYLOAD_BYTES: usize = 20 * 1024 * 1024;
/// Multipart threshold lowered so a 20 MiB payload exercises multipart planning.
const LOW_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
/// Planned part size, yielding two parts for [`MULTIPART_PAYLOAD_BYTES`].
const PLANNED_PART_BYTES: u64 = 16 * 1024 * 1024;

/// Base64 SHA-256 digest in the form upload init and download verification expect.
fn sha256_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes))
}

/// Deterministic non-constant payload, so a misordered or truncated part changes the digest.
///
/// # Panics
/// Never in practice: `index % 251` always fits `u8`.
fn patterned_payload(len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| u8::try_from(index % 251).expect("index modulo 251 fits u8"))
        .collect()
}

/// Builds a real `WyrdClient` bound to `srv` that authenticates with `token`.
///
/// # Panics
/// Panics when the server is not bound or client auth/transport construction fails.
fn client_for(srv: &WyrdTestServer, token: &str) -> WyrdClient {
    let base_url = srv
        .base_url()
        .expect("bound server exposes base URL")
        .to_owned();
    let config = ClientConfig {
        http: HttpConfig {
            base_url: base_url.clone(),
            ..HttpConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(
        &config,
        ResolvedCredential::BearerToken(token.to_owned().into()),
    )
    .expect("client auth builds");
    let transport = HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
    WyrdClient::from_parts(auth, transport, config.grpc)
}

/// Bootstraps a `writer`/`reader` service and exchanges its API key for a JWT.
///
/// # Panics
/// Panics when bootstrap or key exchange fails.
async fn bootstrap_service_jwt(srv: &WyrdTestServer, name: &str) -> String {
    let service = srv
        .bootstrap_service(name, &["editor"])
        .await
        .expect("bootstrap service");
    srv.exchange_api_key(service.api_key().expect("service API key"))
        .await
        .expect("exchange API key")
}

/// Registers the Service Card a journey uploads for, declaring `artifact`'s
/// path and bytes when given, and returns its UID and that file's upload.
///
/// Completion records a card-scoped inventory fact, which Scribe refuses for
/// a Card the tenant never registered; a Card serves only the files it
/// declared.
///
/// # Panics
/// Panics when registration is refused, returns no UID, or plans no upload
/// for a declared file.
async fn register_card(
    client: &WyrdClient,
    artifact: Option<(&str, &[u8])>,
) -> (CardUid, Option<CardUploadEntry>) {
    let artifacts: Vec<_> = artifact
        .iter()
        .map(|(relative_path, content)| {
            serde_json::json!({
                "relative_path": relative_path,
                "sha256": sha256_b64(content),
                "size_bytes": content.len(),
            })
        })
        .collect();
    let registered: DeclareCardResponse = client
        .submit_with_idempotency_key(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards",
            &serde_json::json!({ "submissions": [{
                "apiVersion": "wyrd/v1", "kind": "Service",
                "metadata": { "name": "storage-journey", "version": "1.0.0" },
                "spec": {},
                "artifacts": artifacts
            }] }),
            "storage-journey-card",
        )
        .await
        .expect("register the journey Card");
    let card_uid = registered.outcomes[0]
        .card_ref
        .uid
        .clone()
        .expect("registration returns the Card UID");
    let upload = artifact.map(|_| {
        registered
            .upload_plans
            .into_iter()
            .flat_map(|plan| plan.entries)
            .next()
            .expect("the declared file has an upload")
    });
    (card_uid, upload)
}

/// Starts a bound artifact-storage server over `settings`.
///
/// Storage journeys exercise artifact upload and download only, so the server
/// runs the `direct` target, which composes no Forge worker: a worker
/// refuses staging backends lacking native `start_after` listing (Azure), which
/// is Forge behavior these journeys do not cover.
///
/// # Panics
///
/// Panics when the server fails to start or become ready.
async fn server_from_settings(settings: StorageSettings) -> WyrdTestServer {
    WyrdTestServer::builder()
        .with_bifrost_target_for_test(ServerTarget::Direct)
        .with_storage_settings(settings)
        .start_bound()
        .await
        .expect("start bound storage server")
}

/// Local-filesystem storage settings rooted at `root`, using the journey's multipart tuning.
fn local_settings(root: &Path) -> StorageSettings {
    StorageSettings {
        backend: BackendConfig::Local {
            root: root.to_path_buf(),
        },
        require_encryption: false,
        presign_ttl: Duration::from_mins(10),
        part_size_bytes: PLANNED_PART_BYTES,
        multipart_threshold_bytes: LOW_THRESHOLD_BYTES,
    }
}

/// Load storage settings from the process environment for a cloud journey.
///
/// The mise task supplies `WYRD_STORAGE_URL`, an optional endpoint, and the
/// multipart tuning, so one journey targets either an emulator or the real
/// provider.
///
/// # Panics
/// Panics when the environment is incomplete or selects a backend other than
/// `kind`.
fn configured_settings(kind: StorageBackendKind) -> StorageSettings {
    let settings = settings::from_env().expect("WYRD_STORAGE_URL configures storage");
    assert_eq!(
        settings.backend.kind(),
        kind,
        "WYRD_STORAGE_URL selects the wrong backend"
    );
    settings
}

/// Delete every object a journey against `settings` left in the backend.
///
/// The journey writes one artifact under its own tenant prefix, and the running
/// server publishes audit-log Iceberg metadata under `tenants/<tenant>/` for
/// both the journey tenant and the system owner. Cloud lanes share one durable
/// bucket across runs, so each run removes exactly the prefixes it can produce
/// instead of accumulating 20 MiB artifacts and metadata forever.
///
/// # Panics
/// Panics when the cleanup store cannot be built, a prefix cannot be listed,
/// or an object cannot be deleted, so a lane that silently stops cleaning fails
/// loudly.
async fn purge_journey_objects(settings: &StorageSettings, tenant: DataTenantId) {
    use futures_util::TryStreamExt as _;
    use object_store::ObjectStoreExt as _;

    let objects = wyrd_storage::factory::build_signer(&settings.backend)
        .await
        .expect("cleanup signer builds from the journey settings")
        .objects()
        .expect("cleanup store opens");
    for prefix in [
        tenant.to_string(),
        format!("tenants/{tenant}"),
        format!("tenants/{}", DataTenantId::SYSTEM_OWNER),
    ] {
        let locations: Vec<_> = objects
            .list(Some(&object_store::path::Path::from(prefix)))
            .map_ok(|meta| meta.location)
            .try_collect()
            .await
            .expect("journey prefix lists");
        for location in locations {
            objects
                .delete(&location)
                .await
                .expect("journey object is deleted");
        }
    }
}

/// Drives one complete upload → download round trip through the real client and server.
///
/// Starts a bound server over `settings`, initializes an upload for
/// `relative_path` with `content_size` patterned bytes (which selects the
/// single-PUT or multipart plan against [`LOW_THRESHOLD_BYTES`]), uploads and completes it through `WyrdStorageClient`, uploads and
/// completes the same bytes as two concurrently planned verification File sessions on the
/// same protocol, plans a download, and
/// streams it back with digest and size verification. Each verified
/// completion, single-PUT or multipart, is recorded in the object inventory
/// once as its completed object at its full size. The server is shut down
/// and every object the run could produce is purged *before* the download
/// and inventory outcomes are asserted, so a failed transfer still cleans
/// shared cloud buckets.
///
/// # Panics
/// Panics when server start, bootstrap, upload init/transfer/complete, download
/// init, shutdown, or cleanup fails, or when the verified bytes differ.
///
/// Cancellation or a panic before cleanup can leave the uploaded artifact and
/// audit metadata under this run's tenant prefixes; the next run's purge only
/// covers its own tenant, so such residue must be removed manually.
async fn run_client_server_journey(
    settings: StorageSettings,
    relative_path: &str,
    content_size: usize,
) {
    let srv = server_from_settings(settings.clone()).await;
    let tenant = srv.data_tenant_id();
    let token = bootstrap_service_jwt(&srv, "storage-client-journey").await;
    let client = client_for(&srv, &token);
    let storage = WyrdStorageClient::new(&client);
    let content = patterned_payload(content_size);
    let (card_uid, upload) = register_card(&client, Some((relative_path, &content))).await;
    let init = upload.expect("the journey file has an upload");
    let idempotency_key = "storage-client-journey-001";
    let upload_plan = init.plan.clone();
    storage
        .upload_artifact(
            &init.upload_id,
            &upload_plan,
            content.clone(),
            idempotency_key,
        )
        .await
        .expect("storage client uploads and completes artifact");

    // The same bytes as a verification File: a Card file never supplies one,
    // so it is planned on the same protocol and completed through the same
    // client, after which the next plan reuses its completed record. Two
    // sessions planned before either transfers each own their object, so
    // both complete.
    let files = EvidencePlanRequest {
        files: vec![EvidenceFile {
            sha256: Sha256Hex::digest(&content),
            size_bytes: content.len() as u64,
        }],
    };
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let planned: EvidencePlanResponse = client
            .request_json(
                reqwest::Method::POST,
                "/v1/tenants/test-tenant-1/verification/evidence",
                Some(&files),
            )
            .await
            .expect("File evidence plans");
        let [file] = planned.uploads.as_slice() else {
            panic!("one File upload is planned: {planned:?}");
        };
        assert_eq!(
            std::mem::discriminant(&file.plan),
            std::mem::discriminant(&upload_plan),
            "a File follows the Card file's planner policy"
        );
        sessions.push(file.clone());
    }
    for file in &sessions {
        storage
            .upload_artifact(
                &file.upload_id,
                &file.plan,
                content.clone(),
                &format!("storage-file-journey-{}", file.upload_id),
            )
            .await
            .expect("storage client uploads and completes each File session");
    }
    let reused: EvidencePlanResponse = client
        .request_json(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/verification/evidence",
            Some(&files),
        )
        .await
        .expect("File evidence replans");
    assert!(reused.uploads.is_empty(), "the completed File is reused");

    let download: DownloadInitResponse = client
        .request_json(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards/download/init",
            Some(&DownloadInitRequest {
                card_uid: card_uid.clone(),
                relative_path: relative_path.to_owned(),
                ttl_secs: None,
            }),
        )
        .await
        .expect("download init succeeds");
    let plan = download.plan;
    // The download outcome is held rather than asserted so a transfer failure
    // still reaches the cleanup below; a panic here would strand the uploaded
    // artifact in a durable cloud bucket.
    let destination = NamedTempFile::new().expect("download destination");
    let outcome = storage
        .download_verified(
            &plan,
            destination.path(),
            &sha256_b64(&content),
            content.len() as u64,
        )
        .await;
    let downloaded = tokio::fs::read(destination.path()).await;
    // Held like the download outcome, so a failed read still cleans up.
    let uploads = [&init.upload_id]
        .into_iter()
        .chain(sessions.iter().map(|file| &file.upload_id))
        .map(|upload_id| format!("'{upload_id}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let flushed = srv.flush_bifrost().await;
    let recorded = srv
        .retained_records(
            tenant,
            format!(
                "SELECT DISTINCT intake_id, storage_path, origin, state, \
                 CAST(size_bytes AS VARCHAR) FROM bifrost.storage.objects \
                 WHERE intake_id IN ({uploads}) ORDER BY intake_id"
            ),
        )
        .await;
    srv.shutdown().await.expect("shutdown server");
    purge_journey_objects(&settings, tenant).await;

    flushed.expect("inventory rows publish");
    let recorded = recorded.expect("the inventory reads");
    let mut expected: Vec<_> = [(&init.upload_id, "card_file")]
        .into_iter()
        .chain(sessions.iter().map(|file| (&file.upload_id, "file_upload")))
        .map(|(upload_id, origin)| {
            vec![
                Some(upload_id.to_string()),
                Some(origin.to_owned()),
                Some("completed".to_owned()),
                Some(content_size.to_string()),
            ]
        })
        .collect();
    expected.sort();
    let mut facts: Vec<_> = recorded
        .iter()
        .map(|row| {
            [&row[0], &row[2], &row[3], &row[4]]
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    facts.sort();
    assert_eq!(
        facts, expected,
        "each verified completion records its one object at its size, never its parts or URLs"
    );
    let paths: std::collections::BTreeSet<_> = recorded.iter().map(|row| &row[1]).collect();
    assert_eq!(paths.len(), 3, "each upload owns its object: {recorded:?}");

    outcome.expect("storage client downloads and verifies artifact");
    assert_eq!(
        downloaded.expect("read downloaded artifact"),
        content,
        "client/server round trip preserves bytes"
    );
}

/// Local-backend client/server round trip; always runs in the workspace lane.
///
/// # Panics
/// Panics when the temporary root cannot be created or the journey fails.
#[tokio::test(flavor = "current_thread")]
async fn local_client_server_round_trip() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    run_client_server_journey(
        local_settings(storage_root.path()),
        "local/weights.bin",
        SINGLE_PUT_PAYLOAD_BYTES,
    )
    .await;
}

/// A principal holding no Card permission is refused at both storage entry
/// routes, and each refusal is audited as its own denied decision.
///
/// Upload and download planning are receiving authorization boundaries, so the
/// verdict is recorded before anything about the Card or its objects is
/// disclosed. The journey drives both routes through the real client against a
/// bound server, requires the stable RBAC code on each, and reads retained audit to
/// prove exactly one `denied` row per route.
///
/// # Panics
/// Panics when the server or client cannot start, either route is not refused
/// with the RBAC code, or retained audit lacks exactly one `denied` row per route.
#[tokio::test(flavor = "current_thread")]
async fn storage_routes_refuse_and_audit_an_unprivileged_caller() {
    // Both routes refuse before any storage IO, so the default bound server
    // suffices and no backend is configured.
    let srv = WyrdTestServer::start_bound()
        .await
        .expect("start bound server");
    let service = srv
        .bootstrap_service("storage-unprivileged", &[])
        .await
        .expect("bootstrap service without roles");
    let token = srv
        .exchange_api_key(service.api_key().expect("service API key"))
        .await
        .expect("exchange API key");
    let client = client_for(&srv, &token);
    let card_uid = CardUid::new(FIXED_CARD_UID).expect("card UID");

    let error = client
        .submit_with_idempotency_key::<_, UploadInitResponse>(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards/upload/init",
            &UploadInitRequest {
                card_uid: card_uid.clone(),
                relative_path: "local/denied.bin".to_owned(),
                expected_sha256: sha256_b64(b"denied"),
                expected_size_bytes: 6,
                content_type: None,
            },
            "storage-unprivileged-001",
        )
        .await
        .expect_err("a principal without card:write cannot initialize an upload");
    assert_eq!(error.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    let error = client
        .request_json::<_, DownloadInitResponse>(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards/download/init",
            Some(&DownloadInitRequest {
                card_uid: card_uid.clone(),
                relative_path: "local/denied.bin".to_owned(),
                ttl_secs: None,
            }),
        )
        .await
        .expect_err("a principal without card:read cannot plan a download");
    assert_eq!(error.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    srv.await_audit_retained().await.expect("audit is retained");
    let mut denials: Vec<(String, String)> = srv
        .retained_audit_records(
            srv.data_tenant_id(),
            "operation, outcome",
            "operation IN ('storage.upload.init', 'storage.download.init')",
        )
        .await
        .expect("storage decision rows read")
        .into_iter()
        .map(|record| {
            let mut fields = record.into_iter().map(Option::unwrap_or_default);
            (
                fields.next().unwrap_or_default(),
                fields.next().unwrap_or_default(),
            )
        })
        .collect();
    denials.sort();
    assert_eq!(
        denials,
        vec![
            ("storage.download.init".to_owned(), "denied".to_owned()),
            ("storage.upload.init".to_owned(), "denied".to_owned()),
        ],
        "each refused storage route audits its own denial exactly once"
    );
    srv.shutdown().await.expect("test server shuts down");
}

/// A local upload capability refuses raw storage paths and mismatched bytes, then accepts the declared bytes.
///
/// # Panics
/// Panics when setup fails, the plan is not `LocalFs`, either negative request is
/// accepted or refused with the wrong code, or the valid upload fails.
#[tokio::test(flavor = "current_thread")]
async fn local_upload_capability_rejects_raw_paths_and_bad_bytes() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let srv = server_from_settings(local_settings(storage_root.path())).await;
    let token = bootstrap_service_jwt(&srv, "storage-local-negative").await;
    let client = client_for(&srv, &token);
    let content = b"good";
    let (card_uid, _) = register_card(&client, None).await;
    let init: UploadInitResponse = client
        .submit_with_idempotency_key(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards/upload/init",
            &UploadInitRequest {
                card_uid: card_uid.clone(),
                relative_path: "local/negative.bin".to_owned(),
                expected_sha256: sha256_b64(content),
                expected_size_bytes: content.len() as u64,
                content_type: None,
            },
            "storage-local-negative-001",
        )
        .await
        .expect("upload init succeeds");
    let UploadPlan::LocalFs { put_url, .. } = &init.plan else {
        panic!("local storage returns a LocalFs capability");
    };

    let raw_path = format!(
        "/v1/tenants/test-tenant-1/cards/upload/local/{}",
        init.storage_path
    );
    let error = client
        .request_stream(
            reqwest::Method::PUT,
            &raw_path,
            reqwest::Body::from(content.as_slice()),
        )
        .await
        .expect_err("raw storage paths are not upload capabilities");
    assert_eq!(
        error.code(),
        "WYRD_SPEC_404_NOT_FOUND",
        "a nested storage path matches no upload operation: {error:?}"
    );

    let error = client
        .request_stream(reqwest::Method::PUT, put_url, reqwest::Body::from("bad"))
        .await
        .expect_err("wrong bytes are rejected before the local write");
    assert_eq!(error.code(), "WYRD_STORAGE_400_SIZE_MISMATCH");

    WyrdStorageClient::new(&client)
        .upload_artifact(
            &init.upload_id,
            &init.plan,
            content.to_vec(),
            "storage-local-negative-001",
        )
        .await
        .expect("the opaque capability still accepts the declared bytes");
    srv.shutdown().await.expect("test server shuts down");
}

/// Sets the fixture tenant's own resource `rules` and publishes `used_bytes`
/// as its measured ingress and standalone object bytes.
///
/// # Panics
/// Panics when the rules do not decode or the usage cannot be published.
async fn tenant_usage(srv: &WyrdTestServer, rules: serde_json::Value, used_bytes: u64) {
    let state = srv.state();
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            srv.data_tenant_id(),
            &serde_json::from_value(rules).expect("valid resource rules"),
            used_bytes,
        )
        .await;
}

/// Asserts `error` is the object-capacity refusal of a 10-byte tenant
/// `reject` budget measured at 10 bytes.
///
/// # Panics
/// Panics when `error` is any other refusal or names other violations.
fn assert_capacity_refusal(error: &WyrdError) {
    let WyrdError::ResourceBudgetExceeded { details, .. } = error else {
        panic!("a budget refusal, got {error:?}");
    };
    let [violation] = details["violations"]
        .as_array()
        .expect("violations")
        .as_slice()
    else {
        panic!("one violation: {details}");
    };
    assert_eq!(violation["resource"], "object_storage");
    assert_eq!(violation["origin"], "tenant");
    assert_eq!(violation["used_bytes"], 10);
    assert_eq!(violation["limit_bytes"], 10);
    assert!(violation["measured_at"].is_string(), "{violation}");
    assert!(violation.get("period").is_none(), "capacity has no period");
}

/// An exhausted object-capacity `reject` budget refuses new Card
/// registration, upload authorization, part-URL minting and File planning,
/// while uploads authorized before exhaustion transfer and complete, their
/// completion records the accepted bytes in the object inventory, a
/// completed File is still reused, and reads stay available; an exhausted
/// `allow_and_report` budget admits the same new work.
///
/// # Panics
/// Panics when new work is admitted under `reject`, refused with another
/// code or recorded, or accepted work, reads or reported admission fail.
#[tokio::test(flavor = "current_thread")]
async fn exhausted_object_capacity_refuses_new_storage_and_finishes_accepted_uploads() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let srv = server_from_settings(local_settings(storage_root.path())).await;
    let token = bootstrap_service_jwt(&srv, "storage-budget").await;
    let client = client_for(&srv, &token);
    let storage = WyrdStorageClient::new(&client);
    let content = b"accepted";
    let (card_uid, declared) =
        register_card(&client, Some(("accepted/declared.bin", content))).await;
    let declared = declared.expect("the declared file has an upload");
    let upload_request = |relative_path: &str| UploadInitRequest {
        card_uid: card_uid.clone(),
        relative_path: relative_path.to_owned(),
        expected_sha256: sha256_b64(content),
        expected_size_bytes: content.len() as u64,
        content_type: None,
    };
    let accepted: UploadInitResponse = client
        .submit_with_idempotency_key(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards/upload/init",
            &upload_request("accepted/second.bin"),
            "storage-budget-accepted",
        )
        .await
        .expect("upload init succeeds before exhaustion");
    let files = |content: &[u8]| EvidencePlanRequest {
        files: vec![EvidenceFile {
            sha256: Sha256Hex::digest(content),
            size_bytes: content.len() as u64,
        }],
    };
    let planned: EvidencePlanResponse = client
        .request_json(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/verification/evidence",
            Some(&files(content)),
        )
        .await
        .expect("File evidence plans before exhaustion");
    for file in &planned.uploads {
        storage
            .upload_artifact(
                &file.upload_id,
                &file.plan,
                content.to_vec(),
                "storage-budget-file",
            )
            .await
            .expect("the File completes");
    }

    tenant_usage(
        &srv,
        serde_json::json!({ "object_storage": { "bytes": 10, "on_exhaustion": "reject" } }),
        10,
    )
    .await;

    let card = |name: &str| {
        serde_json::json!({ "submissions": [{
            "apiVersion": "wyrd/v1", "kind": "Service",
            "metadata": { "name": name, "version": "1.0.0" }, "spec": {},
        }] })
    };
    let refused = client
        .submit_with_idempotency_key::<_, DeclareCardResponse>(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards",
            &card("storage-budget-refused"),
            "storage-budget-refused",
        )
        .await
        .expect_err("a new Card is refused");
    assert_capacity_refusal(&refused);
    let missing = client
        .request_json::<(), serde_json::Value>(
            reqwest::Method::GET,
            "/v1/tenants/test-tenant-1/cards/Service/storage-budget-refused/latest",
            None,
        )
        .await
        .expect_err("the refused Card was not registered");
    assert_eq!(missing.problem().status, 404, "{missing:?}");
    let refused = client
        .submit_with_idempotency_key::<_, UploadInitResponse>(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards/upload/init",
            &upload_request("refused/new.bin"),
            "storage-budget-refused-upload",
        )
        .await
        .expect_err("a new upload is refused");
    assert_capacity_refusal(&refused);
    let refused = client
        .request_json::<_, EvidencePlanResponse>(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/verification/evidence",
            Some(&files(b"new File")),
        )
        .await
        .expect_err("a new File upload is refused");
    assert_capacity_refusal(&refused);
    let reused: EvidencePlanResponse = client
        .request_json(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/verification/evidence",
            Some(&files(content)),
        )
        .await
        .expect("a completed File needs no new storage");
    assert!(reused.uploads.is_empty(), "the completed File is reused");
    let refused = client
        .request_json::<(), serde_json::Value>(
            reqwest::Method::POST,
            &format!(
                "/v1/tenants/test-tenant-1/cards/upload/{}/part-url?part_number=1",
                accepted.upload_id
            ),
            None,
        )
        .await
        .expect_err("a new part URL is new transfer authorization");
    assert_capacity_refusal(&refused);

    for (upload_id, plan, key) in [
        (
            &declared.upload_id,
            &declared.plan,
            "storage-budget-declared",
        ),
        (
            &accepted.upload_id,
            &accepted.plan,
            "storage-budget-accepted",
        ),
    ] {
        storage
            .upload_artifact(upload_id, plan, content.to_vec(), key)
            .await
            .expect("an upload authorized before exhaustion completes");
    }
    srv.flush_bifrost().await.expect("the inventory publishes");
    let recorded = ObjectInventory::new(srv.state().registry())
        .card_objects(srv.data_tenant_id(), &card_uid)
        .await
        .expect("the inventory reads");
    for path in ["accepted/declared.bin", "accepted/second.bin"] {
        let file = recorded
            .files
            .get(path)
            .unwrap_or_else(|| panic!("{path} is inventoried: {:?}", recorded.files));
        assert_eq!(
            (file.sha256.as_str(), file.size_bytes),
            (
                sha256_b64(content).as_str(),
                i64::try_from(content.len()).expect("size fits")
            ),
            "completion records the accepted bytes of {path}"
        );
    }
    let destination = NamedTempFile::new().expect("download destination");
    let download: DownloadInitResponse = client
        .request_json(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards/download/init",
            Some(&DownloadInitRequest {
                card_uid: card_uid.clone(),
                relative_path: "accepted/declared.bin".to_owned(),
                ttl_secs: None,
            }),
        )
        .await
        .expect("reads stay available");
    storage
        .download_verified(
            &download.plan,
            destination.path(),
            &sha256_b64(content),
            content.len() as u64,
        )
        .await
        .expect("the completed upload downloads");

    tenant_usage(
        &srv,
        serde_json::json!({ "object_storage": { "bytes": 10, "on_exhaustion": "allow_and_report" } }),
        10,
    )
    .await;
    client
        .submit_with_idempotency_key::<_, DeclareCardResponse>(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards",
            &card("storage-budget-reported"),
            "storage-budget-reported",
        )
        .await
        .expect("a tracking budget admits a new Card");
    client
        .submit_with_idempotency_key::<_, UploadInitResponse>(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/cards/upload/init",
            &upload_request("reported/new.bin"),
            "storage-budget-reported-upload",
        )
        .await
        .expect("a tracking budget admits a new upload");
    srv.shutdown().await.expect("test server shuts down");
}

/// Multipart client/server round trip against the configured S3 or S3-compatible bucket.
///
/// Selected by the owning mise task; `WYRD_STORAGE_URL` must select S3.
///
/// # Panics
/// Panics when the environment selects another backend or the journey fails.
#[tokio::test(flavor = "current_thread")]
async fn s3_multipart_e2e() {
    run_client_server_journey(
        configured_settings(StorageBackendKind::S3),
        "s3-multipart/weights.bin",
        MULTIPART_PAYLOAD_BYTES,
    )
    .await;
}

/// Single-PUT client/server round trip against the configured GCS bucket or
/// emulator: a presigned PUT, the server's signed verification HEAD, and a
/// presigned download.
///
/// Selected by the owning mise task; `WYRD_STORAGE_URL` must select GCS.
///
/// # Panics
/// Panics when the environment selects another backend or the journey fails.
#[tokio::test(flavor = "current_thread")]
async fn gcs_single_put_e2e() {
    run_client_server_journey(
        configured_settings(StorageBackendKind::Gcs),
        "gcs-single-put/weights.bin",
        SINGLE_PUT_PAYLOAD_BYTES,
    )
    .await;
}

/// Multipart client/server round trip against the configured GCS bucket.
///
/// Runs against Floci GCP and real GCS. `WYRD_STORAGE_URL` must select GCS.
///
/// # Panics
/// Panics when the environment selects another backend or the journey fails.
#[tokio::test(flavor = "current_thread")]
async fn gcs_multipart_e2e() {
    run_client_server_journey(
        configured_settings(StorageBackendKind::Gcs),
        "gcs-multipart/weights.bin",
        MULTIPART_PAYLOAD_BYTES,
    )
    .await;
}

/// Multipart client/server round trip against the configured Azure container or emulator.
///
/// Selected by the owning mise task; `WYRD_STORAGE_URL` must select Azure.
///
/// # Panics
/// Panics when the environment selects another backend or the journey fails.
#[tokio::test(flavor = "current_thread")]
async fn azure_multipart_e2e() {
    run_client_server_journey(
        configured_settings(StorageBackendKind::Azure),
        "azure-multipart/weights.bin",
        MULTIPART_PAYLOAD_BYTES,
    )
    .await;
}

/// Plan, transfer, and complete one verification File through the public
/// evidence route and `WyrdStorageClient`, declaring `claimed`'s digest and
/// size but storing `stored`, and return the File's declaration.
///
/// # Errors
/// Returns why planning, transfer, or completion failed.
async fn upload_declared_file(
    client: &WyrdClient,
    claimed: &[u8],
    stored: &[u8],
) -> Result<wyrd_spec::verification::execution::InputDeclaration, String> {
    let planned: EvidencePlanResponse = client
        .request_json(
            reqwest::Method::POST,
            "/v1/tenants/test-tenant-1/verification/evidence",
            Some(&EvidencePlanRequest {
                files: vec![EvidenceFile {
                    sha256: Sha256Hex::digest(claimed),
                    size_bytes: claimed.len() as u64,
                }],
            }),
        )
        .await
        .map_err(|error| format!("the File plans: {error}"))?;
    let [file] = planned.uploads.as_slice() else {
        return Err(format!("one File upload is planned: {planned:?}"));
    };
    WyrdStorageClient::new(client)
        .upload_artifact(
            &file.upload_id,
            &file.plan,
            stored.to_vec(),
            &format!("citation-index-file-{}", file.upload_id),
        )
        .await
        .map_err(|error| format!("the File transfers and completes: {error}"))?;
    Ok(wyrd_spec::verification::execution::InputDeclaration::File {
        sha256: Sha256Hex::digest(claimed),
        size_bytes: claimed.len() as u64,
        format: wyrd_spec::MediaFormat::Text,
        filename: None,
    })
}

/// What a required-citation validation of line 1 quoting `quote` makes of
/// the `policy` File `declaration`, read through a fresh evidence reader of
/// `srv`'s tenant over `index`.
///
/// # Errors
/// Returns why the reader refused the File or could not classify.
///
/// # Panics
/// Panics when the fixed slot name is invalid.
async fn validate_line(
    srv: &WyrdTestServer,
    index: &Arc<wyrd_server_verification::hosted::index::CitationIndex>,
    declaration: wyrd_spec::verification::execution::InputDeclaration,
    quote: &str,
) -> Result<Vec<Option<String>>, String> {
    use vala_verify_eval::EvidenceReader as _;
    use wyrd_spec::verification::execution::{Citation, Locator};

    let slot = wyrd_spec::ids::SlotName::new("policy").expect("slot");
    let evidence = wyrd_server_verification::hosted::evidence::TenantEvidence::new(
        srv.state().verification_state().clone(),
        wyrd_testing::server_journeys::user(srv.data_tenant_id(), []),
        wyrd_server_verification::hosted::HostedLimits::default(),
        wyrd_runtime::resources::ByteLedger::new(u64::MAX),
        Arc::clone(index),
    );
    // The execution owns the pinned declarations. The reader borrows them weakly.
    let slots = Arc::new(std::collections::BTreeMap::from([(
        slot.clone(),
        declaration,
    )]));
    evidence
        .admit(&std::collections::BTreeMap::new(), &slots)
        .await
        .map_err(|error| format!("admission: {error}"))?;
    evidence
        .validate(&[&Citation {
            slot,
            locator: Some(Locator::Lines { start: 1, end: 1 }),
            quote: Some(quote.to_owned()),
        }])
        .await
        .map_err(|error| format!("validation: {error:?}"))
}

/// The index objects `srv` stored for its tenant.
///
/// # Errors
/// Returns why storage could not be listed.
async fn index_objects(srv: &WyrdTestServer) -> Result<Vec<String>, String> {
    let tenant = srv.data_tenant_id();
    srv.state()
        .storage
        .list_objects(&wyrd_storage::tenant_path::ValidatedPath {
            full: format!("{tenant}/citation-index"),
            data_tenant_id: tenant,
            card_uid: String::new(),
            relative_path: "citation-index".to_owned(),
        })
        .await
        .map_err(|error| format!("index objects list: {error}"))
}

/// A cloud client that stores other bytes than the digest it declared
/// never keys the Citation Index by its claim.
///
/// Against GCS or Azure, whose upload completion verifies only the stored
/// object's size, a File declared with one digest but transferred as other
/// bytes of the same size completes through the public evidence route and
/// `WyrdStorageClient`. Its validation is then refused by the evidence
/// reader's own digest check of the bytes it reads back, before any index
/// lookup, so neither the claimed nor the actual digest gets an index
/// object. An honest File's validation builds the one index object, named
/// by the digest of the bytes the server read. Every outcome is held until
/// the server stops and the run's objects are purged from the shared
/// bucket.
///
/// # Panics
/// Panics when the server cannot start, the misleading File does not
/// complete, its claim or bytes reach the index, or the honest File is not
/// indexed by its digest.
async fn run_misleading_hash_journey(settings: StorageSettings) {
    let srv = server_from_settings(settings.clone()).await;
    let tenant = srv.data_tenant_id();
    let token = bootstrap_service_jwt(&srv, "citation-index-cloud").await;
    let client = client_for(&srv, &token);
    let index = Arc::new(wyrd_server_verification::hosted::index::CitationIndex::new(
        wyrd_runtime::resources::ByteLedger::new(u64::MAX),
        u64::MAX,
    ));
    let run = format!("{}", uuid::Uuid::now_v7().simple());
    let claimed = format!("refunds within 30 days {run}");
    let substituted = format!("refunds within 90 days {run}");
    let honest = format!("refunds within 14 days {run}");

    let misleading =
        upload_declared_file(&client, claimed.as_bytes(), substituted.as_bytes()).await;
    let refused = match &misleading {
        Ok(declaration) => Some(validate_line(&srv, &index, declaration.clone(), "90 days").await),
        Err(_) => None,
    };
    let after_refusal = (index.counts(), index_objects(&srv).await);
    let truthful = upload_declared_file(&client, honest.as_bytes(), honest.as_bytes()).await;
    let accepted = match &truthful {
        Ok(declaration) => Some(validate_line(&srv, &index, declaration.clone(), "14 days").await),
        Err(_) => None,
    };
    let after_honest = (index.counts(), index_objects(&srv).await);
    srv.shutdown().await.expect("shutdown server");
    purge_journey_objects(&settings, tenant).await;

    misleading.expect("a size-only cloud completion accepts the misleading File");
    assert_eq!(
        refused.expect("the misleading File was validated"),
        Ok(vec![Some(
            "slot policy has no location {\"lines\":{\"start\":1,\"end\":1}}".to_owned()
        )]),
        "the reader refuses the substituted bytes, so they have no location"
    );
    let (counts, objects) = after_refusal;
    assert_eq!(
        counts,
        wyrd_server_verification::hosted::index::IndexCounts::default(),
        "no lookup ran for unverified bytes"
    );
    assert_eq!(objects, Ok(Vec::new()), "neither digest is indexed");
    truthful.expect("the honest File completes");
    assert_eq!(
        accepted.expect("the honest File was validated"),
        Ok(vec![None])
    );
    let (counts, objects) = after_honest;
    assert_eq!(counts.extracted, 1);
    let digest = Sha256Hex::digest(honest.as_bytes()).to_string();
    let objects = objects.expect("index objects list");
    assert!(
        matches!(&objects[..], [only] if only.ends_with(&format!("/{digest}.json"))),
        "{objects:?}"
    );
}

/// [`run_misleading_hash_journey`] against the configured GCS bucket or
/// emulator.
///
/// Selected by the owning mise task; `WYRD_STORAGE_URL` must select GCS.
///
/// # Panics
/// Panics when the environment selects another backend or the journey fails.
#[tokio::test(flavor = "multi_thread")]
async fn gcs_misleading_client_hash_never_keys_the_citation_index() {
    run_misleading_hash_journey(configured_settings(StorageBackendKind::Gcs)).await;
}

/// [`run_misleading_hash_journey`] against the configured Azure container
/// or emulator.
///
/// Selected by the owning mise task; `WYRD_STORAGE_URL` must select Azure.
///
/// # Panics
/// Panics when the environment selects another backend or the journey fails.
#[tokio::test(flavor = "multi_thread")]
async fn azure_misleading_client_hash_never_keys_the_citation_index() {
    run_misleading_hash_journey(configured_settings(StorageBackendKind::Azure)).await;
}
