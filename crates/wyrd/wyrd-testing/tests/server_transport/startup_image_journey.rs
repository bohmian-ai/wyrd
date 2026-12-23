//! Public Rust SDK half of the `test:server:startup:prod` image journey.
//!
//! `scripts/server/test-startup-prod.sh` starts the official application image and
//! runs these two ignored tests directly against Rust: `write` before a
//! container restart and `verify` after it. Each client is configured only by
//! `WYRD_SERVER_URL` and `WYRD_API_KEY`, so gRPC must reach `wyrd-server`'s
//! public port `50051` through the address derived from the server URL. The
//! tests share the Card uid and table name through `WYRD_STARTUP_STATE_DIR`.
//!
//! `scripts/server/test-kind-autoscale.sh` runs the three `kind_*` phases the
//! same way against port-forwarded pods: `kind_seed` and `kind_append` on the
//! fixed `all` anchor, and `kind_join_read` on the Oracle replica the
//! HorizontalPodAutoscaler added.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wyrd_client::bifrost::BifrostOptions;

use arrow::array::Array;
use arrow_schema::{DataType, Field, Schema};
use wyrd_client::bifrost::{Bifrost, Correlation, TableConfig};
use wyrd_client::cards::Cards;
use wyrd_client::config::ClientConfig;
use wyrd_client::{GlobalConfig, WyrdClient};
use wyrd_spec::ids::CardUid;
use wyrd_spec::vala::api::{BifrostQueryRequest, RegisterOutcome};

/// The checked-in Card with one artifact the journey registers and reads back.
const CARD: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/cards/declare_and_pull/support-model.yaml"
);

/// The artifact the fixture Card declares, as its file name and bytes.
const ARTIFACT_NAME: &str = "support-model.bin";

/// Bytes of the fixture artifact.
const ARTIFACT: &[u8] =
    include_bytes!("../../../../../fixtures/cards/declare_and_pull/support-model.bin");

/// One row of the journey table, as a caller declares it.
#[derive(serde::Serialize)]
struct JourneyRow {
    /// The integer key.
    id: i64,
    /// The text value.
    value: &'static str,
}

impl JourneyRow {
    /// The row as the JSON bytes `Bifrost::insert` accepts.
    fn json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a journey row serializes")
    }
}

/// Directory the script provides for state shared across the restart.
///
/// # Panics
/// Panics when `WYRD_STARTUP_STATE_DIR` is unset; the lane always sets it.
fn state_dir() -> PathBuf {
    PathBuf::from(std::env::var("WYRD_STARTUP_STATE_DIR").expect("lane sets the state dir"))
}

/// A client resolved from the environment alone: server URL plus API key.
///
/// # Panics
/// Panics when the client cannot be constructed from the environment.
fn env_client() -> WyrdClient {
    WyrdClient::with_config(ClientConfig::from_env()).expect("client from environment")
}

/// The journey table: one integer key and one text value.
///
/// # Panics
/// Panics when the static schema is not a valid table declaration.
fn table(fqn: &str) -> TableConfig {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("value", DataType::Utf8, false),
    ]));
    TableConfig::from_arrow(fqn, schema).expect("journey table")
}

/// Poll a strict fused `SELECT id` on `fqn` until it returns `expected`, or fail after 90s.
///
/// Fused visibility is the read contract for acknowledged rows: they are
/// durable in the WAL but publish only when a generation seals, so a
/// published-only read may legitimately miss them. The rows reach the live
/// tail asynchronously, so a bounded poll is the observable contract rather
/// than a synchronization sleep.
///
/// # Panics
/// Panics when the rows never match within the deadline, naming the last
/// query error so a refused read is not mistaken for an empty one.
async fn await_ids(bifrost: &Bifrost, fqn: &str, expected: &[i64]) {
    let request = BifrostQueryRequest {
        params: Vec::new(),
        sql: format!("SELECT id FROM {fqn} ORDER BY id"),
        deadline_ms: Some(30_000),
        profile: false,
        row_limit: None,
    };
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut last = Vec::new();
    let mut last_error = None;
    while Instant::now() < deadline {
        match read_ids(bifrost, &request).await {
            Err(error) => last_error = Some(error.to_string()),
            Ok(ids) => last = ids,
        }
        if last == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("rows {last:?} never matched {expected:?} in {fqn}; last query error: {last_error:?}");
}

/// Run one query and collect its first `Int64` column.
///
/// # Errors
/// Returns the client error that refused or interrupted the query stream.
///
/// # Panics
/// Panics when the first column is not `Int64`.
async fn read_ids(
    bifrost: &Bifrost,
    request: &BifrostQueryRequest,
) -> Result<Vec<i64>, wyrd_client::bifrost::BifrostClientError> {
    let mut stream = bifrost.query(request).await?;
    let mut ids = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        let column = batch
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("id is Int64");
        ids.extend(column.values().iter().copied());
    }
    Ok(ids)
}

/// Before restart: derive gRPC from the server URL, write through HTTP and
/// gRPC, and prove an explicit gRPC override also works.
///
/// Records the registered Card UID and table name in the lane's state
/// directory for [`startup_image_verify`] after the restart.
///
/// # Panics
/// Panics when the environment client or state directory is unavailable;
/// when the server URL is not loopback or gRPC does not derive from it; when
/// connecting a handle (including its API-key exchange), Card registration,
/// either Bifrost connection, table registration, an insert, a flush, or a
/// drain fails; when the table is not newly created; when the override
/// client cannot be built; when both rows are not read back in time; or
/// when the state file cannot be written.
#[tokio::test]
#[ignore = "run by scripts/server/test-startup-prod.sh against the official image"]
async fn startup_image_write() {
    let client = env_client();
    let server_url = client.server_url().to_owned();
    let derived = if server_url.starts_with("https://127.0.0.1:") {
        server_url.clone()
    } else {
        assert!(server_url.starts_with("http://127.0.0.1:"));
        "http://127.0.0.1:50051".to_owned()
    };
    assert_eq!(client.grpc_url(), derived, "gRPC derives from server_url");

    let dir = state_dir();
    let receipt = Cards::connect_with(&client)
        .await
        .expect("handle connects")
        .declare_from_path(std::path::Path::new(CARD))
        .await
        .expect("register a Card with a local artifact");
    let card_uid = receipt.root.uid.expect("registered root carries its uid");

    let fqn = format!("bifrost.datasets.startup_{}", uuid::Uuid::now_v7().simple());
    let bifrost = Bifrost::connect_with(
        &client,
        BifrostOptions {
            table: Some(table(&fqn)),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("Bifrost over derived gRPC");
    assert_eq!(
        bifrost.register().await.expect("register"),
        RegisterOutcome::Created
    );
    bifrost
        .insert(
            JourneyRow {
                id: 1,
                value: "derived",
            }
            .json(),
            Correlation::default(),
        )
        .expect("insert over derived gRPC");
    bifrost
        .flush()
        .await
        .expect("acknowledged over derived gRPC");
    bifrost.shutdown().await.expect("drain");

    let overridden = WyrdClient::with_config(ClientConfig::from_global_with_overrides(
        &GlobalConfig::default(),
        Some(&server_url),
        Some(&derived),
    ))
    .expect("client with explicit gRPC override");
    let explicit = Bifrost::connect_with(
        &overridden,
        BifrostOptions {
            table: Some(table(&fqn)),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("Bifrost over explicit gRPC");
    explicit
        .insert(
            JourneyRow {
                id: 2,
                value: "explicit",
            }
            .json(),
            Correlation::default(),
        )
        .expect("insert over explicit gRPC");
    explicit
        .flush()
        .await
        .expect("acknowledged over explicit gRPC");
    explicit.shutdown().await.expect("drain");
    await_ids(&explicit, &fqn, &[1, 2]).await;

    std::fs::write(dir.join("state"), format!("{card_uid}\n{fqn}\n")).expect("state");
}

/// After restart: the credential, Card, artifact bytes, and acknowledged
/// Bifrost rows written before the restart are all still readable.
///
/// Reads the Card UID and table name [`startup_image_write`] saved.
///
/// # Panics
/// Panics when the state directory or file is missing or malformed, the
/// saved Card UID is invalid, the environment client cannot be built,
/// connecting a handle (including its API-key exchange), the artifact
/// download, the Bifrost connection, or the drain fails, the downloaded
/// artifact differs from the original bytes, or the acknowledged rows are
/// not read back in time.
#[tokio::test]
#[ignore = "run by scripts/server/test-startup-prod.sh against the official image"]
async fn startup_image_verify() {
    let dir = state_dir();
    let state = std::fs::read_to_string(dir.join("state")).expect("write phase state");
    let mut lines = state.lines();
    let card_uid = CardUid::new(lines.next().expect("card uid")).expect("valid card uid");
    let fqn = lines.next().expect("table").to_owned();

    let client = env_client();
    let download = dir.join("download");
    Cards::connect_with(&client)
        .await
        .expect("handle connects")
        .download_artifacts_to(&card_uid, &download)
        .await
        .expect("download the artifact after restart");
    assert_eq!(
        std::fs::read(download.join(ARTIFACT_NAME)).expect("downloaded artifact"),
        ARTIFACT
    );

    let bifrost = Bifrost::connect_with(
        &client,
        BifrostOptions {
            table: Some(table(&fqn)),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("Bifrost after restart");
    await_ids(&bifrost, &fqn, &[1, 2]).await;
    bifrost.shutdown().await.expect("drain");
}

/// Inserts `ids` into `fqn` through `client` and waits for the acknowledgement.
///
/// # Panics
/// Panics when the table cannot be opened or a row is not acknowledged.
async fn insert_ids(client: &WyrdClient, fqn: &str, ids: std::ops::RangeInclusive<i64>) {
    let bifrost = Bifrost::connect_with(
        client,
        BifrostOptions {
            table: Some(table(fqn)),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("Bifrost on the anchor");
    bifrost
        .register()
        .await
        .expect("register or reuse the table");
    for id in ids {
        bifrost
            .insert(
                JourneyRow { id, value: "kind" }.json(),
                Correlation::default(),
            )
            .expect("insert on the anchor");
    }
    bifrost
        .flush()
        .await
        .expect("acknowledged by the anchor's Scribe");
    bifrost.shutdown().await.expect("drain");
}

/// Before the scale-up, through the fixed `all` anchor: its Scribe
/// acknowledges rows `1..=4`, and a fused read through it returns them.
///
/// # Panics
/// Panics when the environment client or seed inserts fail, Bifrost does not
/// connect or drain, rows `1..=4` never read back before the deadline, or the
/// table name cannot be written to the state directory for the later phases.
#[tokio::test]
#[ignore = "run by scripts/server/test-kind-autoscale.sh against a kind cluster"]
async fn kind_seed() {
    let client = env_client();
    let fqn = format!("bifrost.datasets.kind_{}", uuid::Uuid::now_v7().simple());
    insert_ids(&client, &fqn, 1..=4).await;
    let bifrost = Bifrost::connect_with(
        &client,
        BifrostOptions {
            table: Some(table(&fqn)),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("Bifrost for the seed read");
    await_ids(&bifrost, &fqn, &[1, 2, 3, 4]).await;
    bifrost.shutdown().await.expect("drain");
    std::fs::write(state_dir().join("kind_table"), &fqn).expect("kind state");
}

/// After the scale-up, through the anchor again: its Scribe acknowledges
/// rows `5..=8`, which stay in its live tail until a generation seals.
#[tokio::test]
#[ignore = "run by scripts/server/test-kind-autoscale.sh against a kind cluster"]
async fn kind_append() {
    let fqn = std::fs::read_to_string(state_dir().join("kind_table")).expect("seed phase state");
    insert_ids(&env_client(), &fqn, 5..=8).await;
}

/// Oracle replica added by the autoscaler: one strict fused read through it
/// returns all eight rows. The replica owns no Scribe, so the read executes on
/// its own Oracle and must fetch the anchor's live Scribe tail over mTLS; a
/// missing join, handshake, or remote call fails or short-reads.
#[tokio::test]
#[ignore = "run by scripts/server/test-kind-autoscale.sh against a kind cluster"]
async fn kind_join_read() {
    let fqn = std::fs::read_to_string(state_dir().join("kind_table")).expect("seed phase state");
    let bifrost = Bifrost::query_only(&env_client());
    await_ids(&bifrost, &fqn, &(1..=8).collect::<Vec<_>>()).await;
}
