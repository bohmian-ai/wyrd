//! Benchmark-control Scribe journeys requiring `wyrd-testing/bench`.
//!
//! Kept in a separate `required-features = ["bench"]` target so ordinary
//! integration and SDK test builds never pull `wyrd-server/bench` or
//! `bifrost-oracle/bench-support` into their dependency graph.

use arrow::datatypes::{DataType, Field};
use bifrost_oracle::catalog::{CreateTableRequest, TableRef};
use bifrost_oracle::namespaces::BifrostNamespace;
use wyrd_spec::DataTenantId;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::scribe_helpers::{
    append_documents, endpoint_client, published_rows, read_documents, tenant_key, unique_table,
    variant_cohort,
};

/// The benchmark control moves rows only when the platform administrator asks.
///
/// A cohort stays in the memtable until a stage request moves it into staged
/// runs, which answer it exactly and publish nothing. A publish request then
/// publishes it through the production claim path, teaching the process a
/// layout, so the next cohort opens a generation in that layout. A caller with
/// no credential or a tenant credential is refused, and each request the
/// platform administrator makes is audited as a platform decision.
///
/// # Panics
///
/// Panics when the server cannot start, a refusal is not `401`, an append,
/// control request, or read fails, a cohort is not where the control put it,
/// or a control request is not audited.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn benchmark_control_stages_and_publishes_on_request() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let server = WyrdTestServer::builder()
        .with_durable_bifrost_data_root(data_root.path().to_path_buf())
        .start_bound()
        .await
        .expect("the pod starts on a durable data root");
    let tenant = server.data_tenant_id();
    let name = unique_table("benchmark_control");
    let table_ref = TableRef::new(BifrostNamespace::Datasets, &name);
    server
        .create_bifrost_table_for_test(CreateTableRequest {
            table: table_ref.clone(),
            user_fields: vec![
                Field::new("value", DataType::Int64, false),
                wyrd_types::variant::variant_field("v", true),
            ],
            tenant,
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout: None,
        })
        .await
        .expect("the catalog registers the Variant table");
    let table = format!("{}.{name}", BifrostNamespace::Datasets.as_str());
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let scribe = server.bifrost_scribe().expect("the pod owns a Scribe");
    let layouts = || {
        scribe
            .writable_variant_layouts_for_test(tenant, &table_ref)
            .expect("writable layouts are inspectable")
    };

    let stage_url = format!(
        "{}/platform/benchmark/scribe/stage",
        server.base_url().expect("bound HTTP URL")
    );
    let http = reqwest::Client::new();
    let tenant_token = server
        .exchange_api_key(&key)
        .await
        .expect("the tenant key exchanges");
    for (caller, request) in [
        ("no credential", http.post(&stage_url)),
        (
            "a tenant credential",
            http.post(&stage_url)
                .header("x-wyrd-access-token", format!("Bearer {tenant_token}")),
        ),
    ] {
        let refused = request.send().await.expect("the control answers");
        assert_eq!(refused.status(), 401, "{caller} is refused");
        let problem: serde_json::Value = refused.json().await.expect("a problem body");
        assert_eq!(problem["code"], "WYRD_AUTH_401_UNAUTHENTICATED", "{caller}");
    }
    let platform_credential = server
        .initialize_platform_root()
        .await
        .expect("the platform root initializes");
    let platform =
        wyrd_client::Platform::connect_with(&endpoint_client(&server, &platform_credential))
            .await
            .expect("the platform session exchanges");

    let mut expected = variant_cohort(0);
    append_documents(&client, &table, &expected).await;
    assert_eq!(layouts(), [false], "the cohort is in the memtable");
    let staged = platform.stage_scribe().await.expect("the cohort stages");
    assert!(
        staged >= 40,
        "the stage moved the cohort, reported {staged}"
    );
    assert!(layouts().is_empty(), "no writable generation remains");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        0,
        "staging publishes nothing"
    );
    assert_eq!(
        read_documents(&client, &table).await,
        expected,
        "staged runs answer the cohort exactly"
    );
    assert_eq!(
        control_decisions(&server).await,
        1,
        "the stage request is audited as a platform decision"
    );

    let claims = platform
        .publish_scribe()
        .await
        .expect("the cohort publishes");
    assert!(claims >= 1, "the publish claimed the staged cohort");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        expected.len() as u64,
        "every staged row publishes exactly once"
    );
    let learned = scribe
        .learned_variant_layout_for_test(tenant, &table_ref)
        .expect("the published claim teaches the process a layout");
    assert_ne!(
        learned.field_with_name("v").expect("v").data_type(),
        &wyrd_types::variant::variant_storage_type(),
        "the learned layout shreds `v`"
    );

    let learned_rows = variant_cohort(40);
    append_documents(&client, &table, &learned_rows).await;
    expected.extend(learned_rows);
    assert_eq!(
        layouts(),
        [true],
        "the next cohort opens in the learned layout"
    );
    platform
        .stage_scribe()
        .await
        .expect("the learned cohort stages");
    assert!(layouts().is_empty(), "the learned cohort left the memtable");
    assert_eq!(
        read_documents(&client, &table).await,
        expected,
        "learned staged runs union with the published cohort"
    );
    drop(scribe);
    server.shutdown().await.expect("the server drains cleanly");
}

/// Counts the benchmark control's audited platform decisions in the WAL.
///
/// A platform decision is retained under the system owner; until publication
/// retires it, the acknowledged WAL holds every one.
///
/// # Panics
///
/// Panics when audit retention does not settle or the WAL cannot replay.
async fn control_decisions(server: &WyrdTestServer) -> usize {
    server
        .await_audit_retained()
        .await
        .expect("audit retention settles");
    let replayed = bifrost_oracle::scribe::replay::replay_wal_directory(
        server
            .scribe_wal_root_for_test()
            .expect("the in-process server owns a WAL root"),
    )
    .expect("acknowledged WAL replays");
    let mut decisions = 0;
    for stream in replayed.values().filter(|stream| {
        stream.seal_key.tenant == DataTenantId::SYSTEM_OWNER
            && stream.seal_key.table.name == "audit_log"
    }) {
        for record in &stream.data_records {
            let reader =
                arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(record), None)
                    .expect("a WAL record is an Arrow IPC stream");
            for batch in reader {
                let batch = batch.expect("a WAL record decodes");
                let text = |column: &str, row: usize| {
                    batch.column_by_name(column).and_then(|column| {
                        arrow::util::display::array_value_to_string(column, row).ok()
                    })
                };
                decisions += (0..batch.num_rows())
                    .filter(|row| {
                        text("operation", *row).as_deref() == Some("platform.authz")
                            && text("resource", *row).as_deref() == Some("platform:tenants")
                            && text("permission", *row).as_deref() == Some("tenants:suspend")
                    })
                    .count();
            }
        }
    }
    decisions
}
