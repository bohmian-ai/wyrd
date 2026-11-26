//! Tenant administrators set, read and clear table expiration over HTTP.
//!
//! A policy is durable tenant state the Forge maintenance pass reads; setting
//! one deletes nothing. These journeys drive the public routes of a booted
//! server and read the outcome back through the same routes, the published
//! file listing and the retained audit log.

use std::sync::{Mutex, OnceLock};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{DataTypeSpec, FieldSpec, RegisterTableRequest};
use wyrd_testing::WyrdTestServer;

use super::query::ServerJourneyError;

/// Every SQL statement an expiration handler executed, as `(handler span,
/// statement text)`, in execution order.
///
/// Installed once as the process-global subscriber before the server starts,
/// so it sees statements on the server's runtime threads. Only statements
/// emitted inside a `bifrost.expiration.*` handler span are kept; background
/// Forge work and authentication run outside those spans.
static HANDLER_STATEMENTS: OnceLock<&'static StatementCapture> = OnceLock::new();

/// Global layer recording the statements expiration handlers execute.
#[derive(Default)]
struct StatementCapture(Mutex<Vec<(String, String)>>);

impl StatementCapture {
    /// The process's capture, installing it on first use.
    ///
    /// # Panics
    /// Panics when another global subscriber is already installed.
    fn installed() -> &'static Self {
        HANDLER_STATEMENTS.get_or_init(|| {
            let capture: &'static Self = Box::leak(Box::default());
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(capture))
                .expect("install the handler statement capture");
            capture
        })
    }

    /// Takes the statements recorded since the last call.
    ///
    /// # Panics
    /// Panics when the log lock was poisoned.
    fn take(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.0.lock().expect("statement log lock"))
    }

    /// Takes the recorded statements and keeps those that read or write the
    /// expiration domain tables, dropping the tenant binding with `BEGIN` and
    /// the `COMMIT` or rollback of the handler's transaction.
    fn take_domain(&self) -> Vec<(String, String)> {
        self.take()
            .into_iter()
            .filter(|(_, sql)| {
                sql.contains("vala.table_expiration_policies")
                    || sql.contains("vala.bifrost_tables")
            })
            .collect()
    }
}

impl<S> tracing_subscriber::Layer<S> for &'static StatementCapture
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        /// The statement text of one sqlx event: the full SQL when sqlx
        /// abbreviated it, else its summary.
        #[derive(Default)]
        struct Statement {
            summary: String,
            full: String,
        }
        impl Visit for Statement {
            fn record_str(&mut self, field: &Field, value: &str) {
                match field.name() {
                    "summary" => value.clone_into(&mut self.summary),
                    "db.statement" => value.clone_into(&mut self.full),
                    _ => {}
                }
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.record_str(field, format!("{value:?}").trim_matches('"'));
            }
        }
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let Some(handler) = ctx.event_scope(event).and_then(|scope| {
            scope
                .map(|span| span.name())
                .find(|name| name.starts_with("bifrost.expiration."))
        }) else {
            return;
        };
        let mut statement = Statement::default();
        event.record(&mut statement);
        let text = if statement.full.trim().is_empty() {
            statement.summary
        } else {
            statement.full
        };
        self.0
            .lock()
            .expect("statement log lock")
            .push((handler.to_owned(), text));
    }
}

/// Registers one caller-owned dataset holding a single `value` column.
///
/// # Errors
/// Returns the request failure or a refusal status.
async fn register(
    server: &WyrdTestServer,
    jwt: &str,
    name: &str,
) -> Result<(), ServerJourneyError> {
    let (status, body) = call(
        server,
        jwt,
        "POST",
        "/v1/bifrost/tables",
        Some(serde_json::to_value(RegisterTableRequest {
            namespace: "bifrost.datasets".to_owned(),
            name: name.to_owned(),
            fields: vec![FieldSpec {
                name: "value".to_owned(),
                data_type: DataTypeSpec::Int64,
                nullable: false,
                metadata: std::collections::BTreeMap::new(),
            }],
            physical_layout: None,
            compaction_target_file_size_bytes: None,
            compaction_type: None,
        })?),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "register {name}: {body}");
    Ok(())
}

/// Sends one authenticated JSON request and returns its status and body.
///
/// # Errors
/// Returns the request, router or decode failure.
async fn call(
    server: &WyrdTestServer,
    jwt: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> Result<(StatusCode, Value), ServerJourneyError> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    let request = match body {
        Some(body) => request.body(Body::from(serde_json::to_vec(&body)?))?,
        None => request.body(Body::empty())?,
    };
    let response = server.oneshot_authenticated(jwt, request).await?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await?;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, body))
}

/// The route of one dataset's expiration policy.
fn policy_uri(name: &str) -> String {
    format!("/v1/bifrost/tables/bifrost.datasets/{name}/expiration")
}

/// Published files and rows of one dataset, as `(files, rows)`.
///
/// # Errors
/// Returns the fixture query failure.
async fn published(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    name: &str,
) -> Result<(usize, u64), ServerJourneyError> {
    let files = server
        .published_hot_files_for_test(tenant, "bifrost.datasets", name)
        .await?;
    Ok((files.len(), files.iter().map(|file| file.row_count).sum()))
}

/// A fresh tenant administrator's access token for the current process.
///
/// # Errors
/// Returns the bootstrap failure.
async fn admin(server: &WyrdTestServer, name: &str) -> Result<String, ServerJourneyError> {
    let user = server.bootstrap_user(name, &["admin"]).await?;
    Ok(user.jwt().ok_or("a user carries a token")?.to_owned())
}

/// A tenant admin's policy survives a restart and deletes nothing
/// (REQ-031, S01a).
///
/// The admin registers two datasets with published rows and sets a 30-day
/// horizon on one. The write returns the stored policy, the published files
/// are unchanged, and after a restart the same policy reads back on that
/// table while the other stays retained. A maintenance pass over rows newer
/// than the horizon leaves both tables' files in place.
///
/// # Errors
/// Returns the server, bootstrap, request or fixture failure.
///
/// # Panics
/// Panics when a response, the stored policy or the published files differ.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn expiration_policy_survives_restart_and_deletes_nothing() -> Result<(), ServerJourneyError>
{
    let server = WyrdTestServer::start_bound().await?;
    let tenant = server.data_tenant_id();
    let jwt = admin(&server, "expiration-admin").await?;
    let suffix = uuid::Uuid::now_v7().simple().to_string();
    let (kept, expiring) = (format!("kept_{suffix}"), format!("expiring_{suffix}"));
    for name in [&kept, &expiring] {
        register(&server, &jwt, name).await?;
        server
            .seed_bifrost_rows(&format!("bifrost.datasets.{name}"), &[1, 2, 3])
            .await?;
    }
    let before = (
        published(&server, tenant, &kept).await?,
        published(&server, tenant, &expiring).await?,
    );
    assert_eq!(before.1.1, 3, "the rows are published before the policy");

    let horizon = json!({ "amount": 30, "unit": "days" });
    let (status, stored) = call(
        &server,
        &jwt,
        "PUT",
        &policy_uri(&expiring),
        Some(json!({ "horizon": horizon })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored["owner"], "tenant");
    assert_eq!(stored["policy"]["horizon"], horizon);
    assert_eq!(stored["effective"], horizon);
    assert_eq!(
        published(&server, tenant, &expiring).await?,
        before.1,
        "the policy request deletes nothing"
    );

    let server = Box::pin(server.restart_bound(WyrdTestServer::builder())).await?;
    let jwt = admin(&server, "expiration-admin-after").await?;
    let (status, read) = call(&server, &jwt, "GET", &policy_uri(&expiring), None).await?;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["policy"], stored["policy"], "the same durable policy");
    let (status, list) = call(&server, &jwt, "GET", "/v1/bifrost/expiration", None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    let row = |name: &str| {
        list["tables"]
            .as_array()
            .and_then(|tables| tables.iter().find(|table| table["name"] == name))
            .cloned()
    };
    let kept_row = row(&kept).ok_or("the retained dataset is listed")?;
    assert_eq!(kept_row["policy"], Value::Null, "no policy: {kept_row}");
    assert_eq!(kept_row["effective"], Value::Null, "retained: {kept_row}");
    assert_eq!(
        row(&expiring).ok_or("the policy dataset is listed")?["effective"],
        horizon
    );

    let passes = server.completed_forge_scheduler_passes_for_test();
    server.request_forge_maintenance_pass_for_test();
    server
        .wait_for_forge_scheduler_passes_for_test(passes + 1)
        .await;
    assert_eq!(published(&server, tenant, &kept).await?, before.0);
    assert_eq!(
        published(&server, tenant, &expiring).await?,
        before.1,
        "rows newer than the horizon stay"
    );

    server.shutdown().await?;
    Ok(())
}

/// Expiration writes refuse retained tables, invalid horizons, callers
/// without tenant-admin authority and other tenants' tables
/// (REQ-031, S01b).
///
/// A built-in retained table refuses a horizon and a clear, an out-of-range
/// amount is refused, a principal without `table_expiration:write` is denied
/// and audited, and another tenant's administrator cannot see or change the
/// table. The stored policy is unchanged after every refusal.
///
/// # Errors
/// Returns the server, bootstrap, request, fixture or audit failure.
///
/// # Panics
/// Panics when a status, stable code, audit row or the stored policy differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn expiration_refusals_leave_the_policy_unchanged() -> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::start_bound().await?;
    let tenant = server.data_tenant_id();
    let jwt = admin(&server, "expiration-refusal-admin").await?;
    let name = format!("refusals_{}", uuid::Uuid::now_v7().simple());
    register(&server, &jwt, &name).await?;
    let uri = policy_uri(&name);
    let horizon = json!({ "amount": 7, "unit": "days" });
    let (status, stored) = call(
        &server,
        &jwt,
        "PUT",
        &uri,
        Some(json!({ "horizon": horizon })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{stored}");

    let refused = async |token: &str, method: &str, uri: &str, body: Option<Value>| {
        call(&server, token, method, uri, body)
            .await
            .map(|(status, body)| (status, body["code"].as_str().unwrap_or_default().to_owned()))
    };
    let retained = "/v1/bifrost/tables/bifrost.traces/spans/expiration";
    server.ensure_traces_spans_table_for_test(tenant).await?;
    for (token, method, target, body, expected) in [
        (
            jwt.clone(),
            "PUT",
            retained,
            Some(json!({ "horizon": horizon })),
            (
                StatusCode::BAD_REQUEST,
                "WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED",
            ),
        ),
        (
            jwt.clone(),
            "DELETE",
            retained,
            None,
            (
                StatusCode::BAD_REQUEST,
                "WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED",
            ),
        ),
        (
            jwt.clone(),
            "GET",
            retained,
            None,
            (
                StatusCode::BAD_REQUEST,
                "WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED",
            ),
        ),
        (
            jwt.clone(),
            "PUT",
            uri.as_str(),
            Some(json!({ "horizon": { "amount": 0, "unit": "days" } })),
            (
                StatusCode::BAD_REQUEST,
                "WYRD_VALA_400_EXPIRATION_HORIZON_INVALID",
            ),
        ),
        (
            jwt.clone(),
            "PUT",
            uri.as_str(),
            Some(json!({ "horizon": { "amount": 1, "unit": "hours" } })),
            (StatusCode::BAD_REQUEST, "WYRD_SPEC_400_VALIDATION"),
        ),
    ] {
        assert_eq!(
            refused(&token, method, target, body).await?,
            (expected.0, expected.1.to_owned()),
            "{method} {target}"
        );
    }

    let reader = server.bootstrap_user("expiration-non-admin", &[]).await?;
    let reader = reader.jwt().ok_or("a user carries a token")?.to_owned();
    for (method, body) in [
        (
            "PUT",
            Some(json!({ "horizon": { "amount": 1, "unit": "days" } })),
        ),
        ("DELETE", None),
    ] {
        assert_eq!(
            refused(&reader, method, &uri, body).await?,
            (
                StatusCode::FORBIDDEN,
                "WYRD_PERMISSION_403_DENIED_RBAC".to_owned()
            ),
            "{method} without tenant-admin authority"
        );
    }

    let other = server
        .seed_tenant(&format!(
            "expiration-other-{}",
            uuid::Uuid::now_v7().simple()
        ))
        .await?;
    let outsider = server
        .bootstrap_user_in_tenant(other, "expiration-other-admin", &["admin"])
        .await?;
    let outsider = outsider.jwt().ok_or("a user carries a token")?.to_owned();
    for (method, body) in [
        ("GET", None),
        (
            "PUT",
            Some(json!({ "horizon": { "amount": 1, "unit": "days" } })),
        ),
        ("DELETE", None),
    ] {
        assert_eq!(
            refused(&outsider, method, &uri, body).await?,
            (
                StatusCode::NOT_FOUND,
                "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND".to_owned()
            ),
            "{method} from another tenant"
        );
    }
    // The outsider lists only its own tables: none of the first tenant's
    // datasets, whatever deployment-owned tables it sees for itself.
    let (status, list) = call(&server, &outsider, "GET", "/v1/bifrost/expiration", None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        list["tables"]
            .as_array()
            .is_some_and(|tables| tables.iter().all(|table| table["name"] != name.as_str())),
        "another tenant's table is not listed: {list}"
    );

    let (status, after) = call(&server, &jwt, "GET", &uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(
        after["policy"], stored["policy"],
        "every refusal left the policy"
    );

    server.await_audit_retained().await?;
    let predicate = format!(
        "operation IN ('bifrost.expiration.put', 'bifrost.expiration.clear') \
         AND resource = 'bifrost.datasets.{name}' AND outcome = 'denied'"
    );
    server
        .await_retained_audit_count(tenant, &predicate, 2)
        .await?;
    let outsider_predicate =
        format!("operation LIKE 'bifrost.expiration.%' AND resource = 'bifrost.datasets.{name}'");
    server
        .await_retained_audit_count(other, &outsider_predicate, 3)
        .await?;

    let (status, cleared) = call(&server, &jwt, "DELETE", &uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert_eq!(
        cleared["policy"],
        Value::Null,
        "the admin clears the policy"
    );

    server.shutdown().await?;
    Ok(())
}

/// The expiration listing is a bounded page walk, and each listing page and
/// each policy write costs one expiration-domain statement (REQ-031, S01a).
///
/// With five datasets, pages of two follow `next_cursor` through every
/// expirable table exactly once in name order, never more than two per page,
/// and the last page carries no cursor. Set, overwrite, clear and repeated
/// clear over authenticated HTTP each execute exactly one statement against
/// the registration or policy tables inside their handler, apart from the
/// tenant binding and transaction control. An out-of-range limit or an empty
/// cursor is a validation refusal, and an unregistered table refuses a
/// horizon its declaration would also refuse as not found.
///
/// # Errors
/// Returns the server, bootstrap or request failure.
///
/// # Panics
/// Panics when a page exceeds its limit, a table repeats or is missing, or a
/// refusal differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn expiration_listing_pages_through_every_table_once() -> Result<(), ServerJourneyError> {
    let statements = StatementCapture::installed();
    let server = WyrdTestServer::start_bound().await?;
    let jwt = admin(&server, "expiration-pages-admin").await?;
    let suffix = uuid::Uuid::now_v7().simple().to_string();
    let names = (0..5)
        .map(|index| format!("page{index}_{suffix}"))
        .collect::<Vec<_>>();
    for name in &names {
        register(&server, &jwt, name).await?;
    }

    let mut seen = Vec::new();
    let mut uri = "/v1/bifrost/expiration?limit=2".to_owned();
    loop {
        statements.take();
        let (status, page) = call(&server, &jwt, "GET", &uri, None).await?;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(
            statements.take_domain().len(),
            1,
            "one listing statement per page"
        );
        let tables = page["tables"].as_array().ok_or("a page lists tables")?;
        assert!(tables.len() <= 2, "a page holds at most its limit: {page}");
        seen.extend(tables.iter().map(|table| {
            format!(
                "{}.{}",
                table["namespace"].as_str().unwrap_or_default(),
                table["name"].as_str().unwrap_or_default()
            )
        }));
        match page["next_cursor"].as_str() {
            Some(cursor) => uri = format!("/v1/bifrost/expiration?limit=2&cursor={cursor}"),
            None => break,
        }
    }
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(seen, sorted, "name order, each table once");
    for name in &names {
        assert!(
            seen.contains(&format!("bifrost.datasets.{name}")),
            "{name} is listed"
        );
    }

    let uri = policy_uri(&names[0]);
    for (method, body, operation) in [
        (
            "PUT",
            Some(json!({ "horizon": { "amount": 30, "unit": "days" } })),
            "set",
        ),
        (
            "PUT",
            Some(json!({ "horizon": { "amount": 2, "unit": "months" } })),
            "overwrite",
        ),
        ("DELETE", None, "clear"),
        ("DELETE", None, "repeated clear"),
    ] {
        statements.take();
        let (status, view) = call(&server, &jwt, method, &uri, body).await?;
        assert_eq!(status, StatusCode::OK, "{operation}: {view}");
        let domain = statements.take_domain();
        assert_eq!(
            domain.len(),
            1,
            "{operation} runs one expiration statement: {domain:?}"
        );
        assert!(
            domain[0].1.trim_start().starts_with("WITH t AS"),
            "{operation} locks and writes in its one statement: {domain:?}"
        );
    }
    let (status, view) = call(&server, &jwt, "GET", &uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["policy"], Value::Null, "the clears removed the policy");

    for query in ["limit=0", "limit=201", "cursor="] {
        let (status, body) = call(
            &server,
            &jwt,
            "GET",
            &format!("/v1/bifrost/expiration?{query}"),
            None,
        )
        .await?;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("WYRD_SPEC_400_VALIDATION")),
            "{query}: {body}"
        );
    }
    let (status, body) = call(
        &server,
        &jwt,
        "PUT",
        &policy_uri(&format!("missing_{suffix}")),
        Some(json!({ "horizon": { "amount": 0, "unit": "days" } })),
    )
    .await?;
    assert_eq!(
        (status, body["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND")
        ),
        "{body}"
    );

    server.shutdown().await?;
    Ok(())
}
