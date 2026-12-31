//! Files and batches: replay convergence, claims, reauthorization, and bounded
//! listing.

use super::*;

/// Builds a replica over `fixture` whose engine dispatches over HTTP and whose
/// `deepseek-file` credential binding reads `secret` for `tenant`.
///
/// # Panics
///
/// Panics when the fixed binding name is invalid or the HTTP gateway dispatch
/// cannot be built.
async fn http_replica(fixture: &PgFixture, tenant: DataTenantId, secret: &Path) -> GatewayState {
    let state = test_state(fixture).await.with_owners_for_test(|owners| {
        owners.gateway = Arc::new(crate::Gateway::new(
            crate::config::GatewayConfig {
                endpoints: wyrd_gateway::BuiltinEndpoints::default(),
                price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                credential_bindings: std::collections::BTreeMap::from([(
                    wyrd_spec::ids::CredentialBindingName::new("deepseek-file").expect("binding"),
                    crate::config::GatewayCredentialBinding {
                        secret: wyrd_spec::security::SecretRef::File {
                            path: secret.display().to_string(),
                        },
                        assignment: wyrd_gateway::CredentialAssignment {
                            host: Some("127.0.0.1".to_owned()),
                            ..assigned(tenant, "deepseek")
                        },
                    },
                )]),
                secret_backends: std::collections::BTreeMap::new(),
            },
            GatewayEngine::new(
                CredentialResolver::default(),
                DeploymentHealth::default(),
                wyrd_gateway::HttpProviderDispatch::new(
                    skald_providers::EndpointPolicy::new(false),
                    wyrd_gateway::BuiltinEndpoints::default(),
                )
                .expect("gateway dispatch builds"),
            ),
            None,
        ));
    });
    serving(state).await
}

/// Proves the Batches lifecycle across two replicas and tenants: an upload
/// reaches the provider with native models and pins its deployment; a
/// creation replayed while pending conflicts, and replayed once created on
/// another replica returns the same batch without a second provider batch; a
/// provider refusal releases its claim; reads, lists, cancellation, output
/// content, and file deletion use Wyrd ids; and another tenant sees nothing.
///
/// # Panics
///
/// Panics when the fixture, provider mock, or configuration cannot be set up,
/// or when a lifecycle, replay, isolation, or provider-request assertion
/// differs.
#[tokio::test]
async fn gateway_batches_converge_replays_on_one_upstream_batch() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    let provider_batch = |status: &str| {
        json!({"id": "b-up-1", "object": "batch", "status": status, "endpoint": "/v1/chat/completions",
               "input_file_id": "file-up-1", "output_file_id": "out-up-1", "error_file_id": null})
    };
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "purpose": "batch"})),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .and(body_partial_json(json!({"completion_window": "bad"})))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"error": {"message": "bad window", "type": "invalid_request_error"}}),
        ))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .and(body_partial_json(json!({"input_file_id": "file-up-1"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(provider_batch("validating"))
                .set_delay(Duration::from_secs(2)),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/batches/b-up-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("completed")))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches/b-up-1/cancel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("cancelling")))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/files/out-up-1/content"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("{\"custom_id\":\"a\"}\n", "application/octet-stream"),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/v1/files/file-up-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "deleted": true})),
        )
        .mount(&upstream)
        .await;

    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let a = http_replica(&fixture, tenant, secret.path()).await;
    let b = http_replica(&fixture, tenant, secret.path()).await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&a);
    gateway
        .put_credential(
            &admin,
            &wyrd_spec::ids::ProviderCredentialName::new("deepseek-key").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek-key", "provider": "deepseek",
                "source": {"environment": {"binding": "deepseek-file"}}
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("credential stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("deepseek").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": {"bearer": {"credential": "deepseek-key"}},
                "capabilities": ["batches"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let caller = invoker(
        tenant,
        7,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    );
    let received = |route: &'static str, verb: &'static str| {
        let upstream = &upstream;
        async move {
            upstream
                .received_requests()
                .await
                .expect("recording")
                .into_iter()
                .filter(|request| request.url.path() == route && request.method.as_str() == verb)
                .count()
        }
    };

    // Upload: the batch JSONL reaches the provider with native models.
    let line = |id: &str, model: &str| {
        json!({"custom_id": id, "method": "POST", "url": "/v1/chat/completions",
               "body": {"model": model, "messages": [{"role": "user", "content": "hi"}]}})
        .to_string()
    };
    let form = |jsonl: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
        );
        let body = format!(
            "--wyrd\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n{jsonl}\r\n--wyrd--\r\n"
        );
        (headers, axum::body::Bytes::from(body))
    };
    let mixed = format!(
        "{}\n{}",
        line("a", "deepseek/deepseek-chat"),
        line("b", "deepseek/other")
    );
    let (headers, body) = form(&mixed);
    let rejected = routes::upload_file(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        headers,
        Ok(body),
    )
    .await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(rejected).await["error"]["param"],
        "file[1].body.model"
    );
    assert_eq!(
        received("/v1/files", "POST").await,
        0,
        "invalid input never uploads"
    );
    let jsonl = format!(
        "{}\n{}",
        line("a", "deepseek/deepseek-chat"),
        line("b", "deepseek/deepseek-chat")
    );
    let (headers, body) = form(&jsonl);
    let uploaded = routes::upload_file(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        headers,
        Ok(body),
    )
    .await;
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file = body_json(uploaded).await;
    let file_id = file["id"].as_str().expect("file id").to_owned();
    assert!(
        file_id.starts_with("file-") && file_id != "file-up-1",
        "{file}"
    );
    assert_eq!(file["bytes"], jsonl.len());
    let sent = upstream
        .received_requests()
        .await
        .expect("recording")
        .into_iter()
        .find(|request| request.url.path() == "/v1/files")
        .expect("upload dispatched");
    let sent = String::from_utf8_lossy(&sent.body);
    assert!(
        sent.contains("\"model\":\"deepseek-chat\"") && !sent.contains("deepseek/deepseek-chat"),
        "lines reach the provider with native models: {sent}"
    );

    // A refused creation releases its claim.
    let create = |state: &GatewayState, window: &str| {
        routes::create_batch(
            State(state.clone()),
            Ok(wyrd_server_http::HttpCaller(caller.clone())),
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "input_file_id": file_id,
                "endpoint": "/v1/chat/completions",
                "completion_window": window,
            }))),
        )
    };
    let refused = create(&a, "bad").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let pending = || async {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let rows: Vec<Option<String>> =
            sqlx::query_scalar("SELECT upstream_batch_id FROM wyrd.gateway_batches")
                .fetch_all(&mut **conn.transaction())
                .await
                .expect("batches read");
        conn.commit().await.expect("read commits");
        rows
    };
    assert!(
        pending().await.is_empty(),
        "a provider refusal releases its claim"
    );

    // Replica A's creation is pending: B's identical replay conflicts without
    // dispatch; once created, B's replay returns the same batch.
    let first = tokio::spawn(create(&a, "24h"));
    tokio::time::timeout(Duration::from_secs(10), async {
        while pending().await != [None] {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the creation claims its fence");
    let conflict = create(&b, "24h").await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_json(conflict).await["error"]["code"],
        "WYRD_GATEWAY_409_RESOURCE_CONFLICT"
    );
    let created = first.await.expect("creation task");
    assert_eq!(created.status(), StatusCode::OK);
    let created = body_json(created).await;
    let batch_id = created["id"].as_str().expect("batch id").to_owned();
    assert!(batch_id.starts_with("batch_"), "{created}");
    assert_eq!(created["input_file_id"], file_id.as_str());
    assert_eq!(created["status"], "validating");
    let replayed = create(&b, "24h").await;
    assert_eq!(replayed.status(), StatusCode::OK);
    let replayed = body_json(replayed).await;
    assert_eq!(replayed["id"], batch_id.as_str());
    assert_eq!(
        replayed["status"], "completed",
        "a replay returns the refreshed batch"
    );
    assert_eq!(
        received("/v1/batches", "POST").await,
        2,
        "one refused and one created provider batch; the replays created none"
    );

    // Reads, list, output content, and cancellation use Wyrd ids.
    let read = routes::get_batch(
        State(b.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        HeaderMap::new(),
        axum::extract::Path(batch_id.clone()),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let read = body_json(read).await;
    let output = format!("file-{}-output", batch_id.trim_start_matches("batch_"));
    assert_eq!(read["output_file_id"], output.as_str());
    assert_eq!(read["error_file_id"], Value::Null);
    let listed = routes::list_batches(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        Ok(axum::extract::Query(
            wyrd_spec::gateway::openai::GatewayBatchListQuery {
                after: None,
                limit: None,
            },
        )),
    )
    .await;
    let listed = body_json(listed).await;
    assert_eq!(listed["data"].as_array().map(Vec::len), Some(1), "{listed}");
    assert_eq!(listed["data"][0]["id"], batch_id.as_str());
    assert_eq!(listed["has_more"], false);
    let content = routes::file_content(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        HeaderMap::new(),
        axum::extract::Path(output),
    )
    .await;
    assert_eq!(content.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(content.into_body(), usize::MAX)
            .await
            .expect("content reads"),
        "{\"custom_id\":\"a\"}\n".as_bytes()
    );
    let cancelled = routes::cancel_batch(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        HeaderMap::new(),
        axum::extract::Path(batch_id.clone()),
    )
    .await;
    assert_eq!(body_json(cancelled).await["status"], "cancelling");

    // Another tenant sees neither the batch nor the file.
    let other = fixture
        .seed_additional_tenant("gateway-batches-other")
        .await
        .expect("tenant b");
    let outsider = invoker(
        other,
        9,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    );
    let hidden = routes::get_batch(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(outsider.clone())),
        HeaderMap::new(),
        axum::extract::Path(batch_id.clone()),
    )
    .await;
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    let hidden_file = routes::get_file(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(outsider.clone())),
        axum::extract::Path(file_id.clone()),
    )
    .await;
    assert_eq!(hidden_file.status(), StatusCode::NOT_FOUND);
    let empty = routes::list_batches(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(outsider)),
        Ok(axum::extract::Query(
            wyrd_spec::gateway::openai::GatewayBatchListQuery {
                after: None,
                limit: None,
            },
        )),
    )
    .await;
    assert_eq!(body_json(empty).await["data"], json!([]));

    // Deleting the input file keeps its batch.
    let metadata = routes::get_file(
        State(b.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        axum::extract::Path(file_id.clone()),
    )
    .await;
    assert_eq!(body_json(metadata).await["filename"], "in.jsonl");
    let deleted = routes::delete_file(
        State(b.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        HeaderMap::new(),
        axum::extract::Path(file_id.clone()),
    )
    .await;
    assert_eq!(
        body_json(deleted).await,
        json!({"id": file_id, "object": "file", "deleted": true})
    );
    let gone = routes::get_file(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        axum::extract::Path(file_id.clone()),
    )
    .await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    let kept = routes::get_batch(
        State(a.clone()),
        Ok(wyrd_server_http::HttpCaller(caller)),
        HeaderMap::new(),
        axum::extract::Path(batch_id),
    )
    .await;
    assert_eq!(kept.status(), StatusCode::OK);
    drain_gateway(&a).await;
    drain_gateway(&b).await;
}

/// Stores the `deepseek` deployment serving `deepseek/deepseek-chat`
/// Batches from `base_url` through `replica`, and returns a caller that may
/// invoke every `deepseek` model.
///
/// # Panics
///
/// Panics when the credential or deployment cannot be stored.
async fn batch_deployment(replica: &GatewayState, tenant: DataTenantId, base_url: &str) -> Caller {
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(replica);
    gateway
        .put_credential(
            &admin,
            &wyrd_spec::ids::ProviderCredentialName::new("deepseek-key").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek-key", "provider": "deepseek",
                "source": {"environment": {"binding": "deepseek-file"}}
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("credential stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("deepseek").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek",
                "adapter": {"openai_compatible": {"base_url": base_url}},
                "auth": {"bearer": {"credential": "deepseek-key"}},
                "capabilities": ["batches"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    invoker(
        tenant,
        7,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    )
}

/// An exhausted tenant ingress `reject` budget refuses new provider batch
/// work, a file upload or a batch creation, with the typed budget refusal
/// before any provider request, while retrieving, cancelling and reading or
/// deleting the files of a batch created earlier still reach the provider;
/// an exhausted `allow_and_report` budget admits a new upload.
///
/// # Panics
///
/// Panics when the fixture, provider mock, or configuration cannot be set up,
/// or when a status, refusal, or provider-request assertion differs.
#[tokio::test]
async fn exhausted_resource_budget_refuses_new_batch_work_and_keeps_accepted_batches() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    let provider_batch = |status: &str| {
        json!({"id": "b-up-1", "object": "batch", "status": status, "endpoint": "/v1/chat/completions",
               "input_file_id": "file-up-1", "output_file_id": "out-up-1", "error_file_id": null})
    };
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "purpose": "batch"})),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("validating")))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/batches/b-up-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("completed")))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches/b-up-1/cancel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("cancelling")))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/files/out-up-1/content"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("{\"custom_id\":\"a\"}\n", "application/octet-stream"),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/v1/files/file-up-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "deleted": true})),
        )
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let state = http_replica(&fixture, tenant, secret.path()).await;
    let caller = batch_deployment(&state, tenant, &format!("{}/v1", upstream.uri())).await;
    let upload = || {
        let line = json!({"custom_id": "a", "method": "POST", "url": "/v1/chat/completions",
            "body": {"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}]}});
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
        );
        let form = format!(
            "--wyrd\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n{line}\r\n--wyrd--\r\n"
        );
        routes::upload_file(
            State(state.clone()),
            Ok(wyrd_server_http::HttpCaller(caller.clone())),
            headers,
            Ok(axum::body::Bytes::from(form)),
        )
    };
    let create = |file_id: &str, n: &str| {
        routes::create_batch(
            State(state.clone()),
            Ok(wyrd_server_http::HttpCaller(caller.clone())),
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "input_file_id": file_id, "endpoint": "/v1/chat/completions",
                "completion_window": "24h", "metadata": {"n": n},
            }))),
        )
    };
    let received = |route: &'static str, verb: &'static str| {
        let upstream = &upstream;
        async move {
            upstream
                .received_requests()
                .await
                .expect("recording")
                .into_iter()
                .filter(|request| request.url.path() == route && request.method.as_str() == verb)
                .count()
        }
    };
    let assert_refused = |response: Response| async move {
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            body_json(response).await["error"]["code"],
            "WYRD_USAGE_429_BUDGET_EXCEEDED"
        );
    };

    let uploaded = upload().await;
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file_id = body_json(uploaded).await["id"]
        .as_str()
        .expect("file id")
        .to_owned();
    let created = create(&file_id, "accepted").await;
    assert_eq!(created.status(), StatusCode::OK);
    let batch_id = body_json(created).await["id"]
        .as_str()
        .expect("batch id")
        .to_owned();

    exhaust_ingress(&fixture, &state, "reject").await;
    assert_refused(upload().await).await;
    assert_refused(create(&file_id, "new").await).await;
    assert_eq!(received("/v1/files", "POST").await, 1, "no new upload");
    assert_eq!(received("/v1/batches", "POST").await, 1, "no new batch");

    let batch = |id: String| axum::extract::Path(id);
    let read = routes::get_batch(
        State(state.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        HeaderMap::new(),
        batch(batch_id.clone()),
    )
    .await;
    assert_eq!(body_json(read).await["status"], "completed");
    let output = format!("file-{}-output", batch_id.trim_start_matches("batch_"));
    let content = routes::file_content(
        State(state.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        HeaderMap::new(),
        batch(output),
    )
    .await;
    assert_eq!(content.status(), StatusCode::OK);
    let cancelled = routes::cancel_batch(
        State(state.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        HeaderMap::new(),
        batch(batch_id),
    )
    .await;
    assert_eq!(body_json(cancelled).await["status"], "cancelling");
    let deleted = routes::delete_file(
        State(state.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        HeaderMap::new(),
        batch(file_id),
    )
    .await;
    assert_eq!(body_json(deleted).await["deleted"], true);
    assert_eq!(received("/v1/batches/b-up-1", "GET").await, 1);
    assert_eq!(received("/v1/batches/b-up-1/cancel", "POST").await, 1);
    assert_eq!(received("/v1/files/out-up-1/content", "GET").await, 1);
    assert_eq!(received("/v1/files/file-up-1", "DELETE").await, 1);

    exhaust_ingress(&fixture, &state, "allow_and_report").await;
    assert_eq!(upload().await.status(), StatusCode::OK, "tracking admits");
    drain_gateway(&state).await;
}

/// Batch creations release their replay claim exactly when no provider can
/// have created the batch: a drain refusal on one replica and an unusable
/// credential both leave nothing pending, so the identical creation succeeds
/// with one provider batch, while a provider `5xx` keeps the claim and the
/// identical replay conflicts.
///
/// # Panics
///
/// Panics when the fixture, provider mock, or configuration cannot be set up,
/// or when a status, claim, or provider-request assertion differs.
#[tokio::test]
async fn gateway_batch_creations_release_claims_only_without_dispatch() {
    let _telemetry = wyrd_telemetry::init(wyrd_telemetry::TelemetryConfig {
        filter: "info,wyrd_server::components::gateway=debug".to_owned(),
        ..Default::default()
    })
    .expect("gateway test tracing installs");
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "purpose": "batch"})),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .and(body_partial_json(json!({"metadata": {"n": "5xx"}})))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"error": {"message": "overloaded", "type": "server_error"}})),
        )
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "b-up-1", "object": "batch", "status": "validating",
            "endpoint": "/v1/chat/completions", "input_file_id": "file-up-1",
        })))
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let scribe = Arc::new(RecordingScribe::default());
    let a = crate::state::test_support::record_scribe(
        &scribe,
        http_replica(&fixture, tenant, secret.path()).await,
    );
    let b = crate::state::test_support::record_scribe(
        &scribe,
        http_replica(&fixture, tenant, secret.path()).await,
    );
    let c = crate::state::test_support::record_scribe(
        &scribe,
        http_replica(&fixture, tenant, secret.path()).await,
    );
    let d = crate::state::test_support::record_scribe(
        &scribe,
        http_replica(&fixture, tenant, secret.path()).await,
    );
    let caller = batch_deployment(&b, tenant, &format!("{}/v1", upstream.uri())).await;
    let line = json!({"custom_id": "a", "method": "POST", "url": "/v1/chat/completions",
        "body": {"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}]}});
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
    );
    let form = format!(
        "--wyrd\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n{line}\r\n--wyrd--\r\n"
    );
    let uploaded = routes::upload_file(
        State(b.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        headers,
        Ok(axum::body::Bytes::from(form)),
    )
    .await;
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file_id = body_json(uploaded).await["id"]
        .as_str()
        .expect("file id")
        .to_owned();
    let create = |state: &GatewayState, n: &str| {
        routes::create_batch(
            State(state.clone()),
            Ok(wyrd_server_http::HttpCaller(caller.clone())),
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "input_file_id": file_id, "endpoint": "/v1/chat/completions",
                "completion_window": "24h", "metadata": {"n": n},
            }))),
        )
    };
    let pending = || async {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.gateway_batches WHERE upstream_batch_id IS NULL",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("claims read");
        conn.commit().await.expect("read commits");
        count
    };
    let created = || async {
        upstream
            .received_requests()
            .await
            .expect("recording")
            .into_iter()
            .filter(|request| request.url.path() == "/v1/batches")
            .count()
    };

    // A draining replica refuses before dispatch; the replay on B creates once.
    a.shutdown_token.cancel();
    let drained = create(&a, "drain").await;
    assert_eq!(drained.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(pending().await, 0, "a drain refusal releases its claim");
    assert_eq!(create(&b, "drain").await.status(), StatusCode::OK);
    assert_eq!(created().await, 1);

    // A credential readable by others is refused before dispatch and cools B's deployment;
    // once restored, the identical creation on C creates once.
    std::fs::set_permissions(secret.path(), Permissions::from_mode(0o644))
        .expect("secret becomes readable by others");
    let unusable = create(&b, "credential").await;
    assert!(unusable.status().is_server_error(), "{}", unusable.status());
    assert_eq!(
        pending().await,
        0,
        "a credential failure releases its claim"
    );
    assert_eq!(created().await, 1, "no provider request was sent");
    std::fs::set_permissions(secret.path(), Permissions::from_mode(0o600))
        .expect("secret becomes owner-only");
    let restored = create(&c, "credential").await;
    let status = restored.status();
    assert_eq!(status, StatusCode::OK, "{}", body_json(restored).await);
    assert_eq!(created().await, 2);

    // A provider 5xx may have created the batch: the claim stays and the
    // identical replay conflicts without another provider request.
    let overloaded = create(&c, "5xx").await;
    assert_eq!(overloaded.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(pending().await, 1, "a provider 5xx keeps its claim");
    assert_eq!(create(&c, "5xx").await.status(), StatusCode::CONFLICT);
    assert_eq!(created().await, 3);

    // A denied creation is refused by its one audited decision before any
    // claim exists.
    drain_gateway(&a).await;
    drain_gateway(&b).await;
    drain_gateway(&c).await;
    let decisions = audit_decisions(&scribe, tenant).len();
    let denied = routes::create_batch(
        State(c.clone()),
        Ok(wyrd_server_http::HttpCaller(invoker(tenant, 9, []))),
        HeaderMap::new(),
        Ok(JsonBody::from(json!({
            "input_file_id": file_id, "endpoint": "/v1/chat/completions",
            "completion_window": "24h", "metadata": {"n": "denied"},
        }))),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(pending().await, 1, "a denial claims nothing");
    drain_gateway(&c).await;
    assert_eq!(audit_decisions(&scribe, tenant).len(), decisions + 1);

    // A caller that leaves while its claim is held on the batch table on
    // healthy replica D, before dispatch, has its claim committed and then
    // released by tracked server work without a provider request; the
    // identical replay then creates once.
    let mut lock = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    sqlx::query("LOCK TABLE wyrd.gateway_batches IN EXCLUSIVE MODE")
        .execute(&mut **lock.transaction())
        .await
        .expect("batch table locks");
    let abandoned = tokio::spawn(create(&d, "abandoned"));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE NOT granted \
                 AND relation = 'wyrd.gateway_batches'::regclass",
            )
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("locks read");
            conn.commit().await.expect("read commits");
            if waiting > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the creation waits on its claim");
    abandoned.abort();
    assert!(abandoned.await.is_err_and(|error| error.is_cancelled()));
    lock.commit().await.expect("batch table releases");
    drain_gateway(&d).await;
    assert_eq!(pending().await, 1, "the abandoned claim is released");
    assert_eq!(
        created().await,
        3,
        "the abandoned creation never dispatched"
    );
    let replayed = create(&d, "abandoned").await;
    let status = replayed.status();
    assert_eq!(status, StatusCode::OK, "{}", body_json(replayed).await);
    assert_eq!(created().await, 4);
    drain_gateway(&a).await;
    drain_gateway(&b).await;
    drain_gateway(&c).await;
    drain_gateway(&d).await;
}

/// Batch dispatch is authorized against the snapshot that routes it, not the
/// one `create` authorized before claiming: while a database barrier holds an
/// `all` caller's creation after its first decision, the deployment turns
/// `granted`; the released creation is then denied and audited before any
/// provider request and leaves no pending claim, and the identical replay of
/// an already created batch is denied before its provider refresh. A caller
/// whose grant names the deployment still creates through the same race.
///
/// # Panics
///
/// Panics when the fixture, provider mock, barrier, or configuration cannot
/// be set up, or when a status, claim, audit, or provider-request assertion
/// differs.
#[tokio::test]
async fn gateway_batch_dispatch_reauthorizes_against_its_routing_snapshot() {
    let _telemetry = wyrd_telemetry::init(wyrd_telemetry::TelemetryConfig {
        filter: "info,wyrd_server::components::gateway=debug".to_owned(),
        ..Default::default()
    })
    .expect("gateway test tracing installs");
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "purpose": "batch"})),
        )
        .mount(&upstream)
        .await;
    let provider_batch = |status: &str| {
        json!({"id": "b-up-1", "object": "batch", "status": status,
               "endpoint": "/v1/chat/completions", "input_file_id": "file-up-1"})
    };
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("validating")))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/batches/b-up-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("completed")))
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let scribe = Arc::new(RecordingScribe::default());
    let state = crate::state::test_support::record_scribe(
        &scribe,
        http_replica(&fixture, tenant, secret.path()).await,
    );
    let base_url = format!("{}/v1", upstream.uri());
    let scoped = batch_deployment(&state, tenant, &base_url).await;
    let open = invoker(tenant, 8, [open_access()]);
    let admin = admin(tenant);
    // Replaces the `deepseek` deployment with the given `access`.
    let deploy = |access: &'static str| {
        let (state, admin, base_url) = (&state, &admin, &base_url);
        async move {
            GatewayAdministration::new(state)
                .put_deployment(
                    admin,
                    &ProviderDeploymentName::new("deepseek").expect("name"),
                    serde_json::from_value(json!({
                        "name": "deepseek",
                        "adapter": {"openai_compatible": {"base_url": base_url}},
                        "auth": {"bearer": {"credential": "deepseek-key"}},
                        "capabilities": ["batches"],
                        "access": access,
                    }))
                    .expect("deployment decodes"),
                )
                .await
                .expect("deployment stores");
        }
    };
    let line = json!({"custom_id": "a", "method": "POST", "url": "/v1/chat/completions",
        "body": {"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}]}});
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
    );
    let form = format!(
        "--wyrd\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n{line}\r\n--wyrd--\r\n"
    );
    let uploaded = routes::upload_file(
        State(state.clone()),
        Ok(wyrd_server_http::HttpCaller(scoped.clone())),
        headers,
        Ok(axum::body::Bytes::from(form)),
    )
    .await;
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file_id = body_json(uploaded).await["id"]
        .as_str()
        .expect("file id")
        .to_owned();
    let create = |caller: &Caller, n: &str| {
        routes::create_batch(
            State(state.clone()),
            Ok(wyrd_server_http::HttpCaller(caller.clone())),
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "input_file_id": file_id, "endpoint": "/v1/chat/completions",
                "completion_window": "24h", "metadata": {"n": n},
            }))),
        )
    };
    let pending = || async {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.gateway_batches WHERE upstream_batch_id IS NULL",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("claims read");
        conn.commit().await.expect("read commits");
        count
    };
    let received = |verb: &'static str| {
        let upstream = &upstream;
        async move {
            upstream
                .received_requests()
                .await
                .expect("recording")
                .into_iter()
                .filter(|request| {
                    request.url.path().starts_with("/v1/batches") && request.method.as_str() == verb
                })
                .count()
        }
    };
    // Holds `caller`'s creation `n` on the batch table after its first
    // decision, turns the deployment `granted`, then releases it.
    let race = |caller: &Caller, n: &'static str| {
        let (fixture, deploy) = (&fixture, &deploy);
        let creation = Box::pin(create(caller, n));
        async move {
            let mut barrier = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            sqlx::query("LOCK TABLE wyrd.gateway_batches IN EXCLUSIVE MODE")
                .execute(&mut **barrier.transaction())
                .await
                .expect("barrier locks");
            let creation = tokio::spawn(creation);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_locks WHERE NOT granted \
                         AND relation = 'wyrd.gateway_batches'::regclass",
                    )
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("locks read");
                    conn.commit().await.expect("read commits");
                    if waiting > 0 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the authorized creation waits on its claim");
            deploy("granted").await;
            barrier.commit().await.expect("barrier releases");
            let answer = creation.await.expect("creation task");
            deploy("open").await;
            answer
        }
    };

    // An `all` caller creates while the deployment is open.
    let created = create(&open, "replay").await;
    assert_eq!(created.status(), StatusCode::OK);
    assert_eq!(received("POST").await, 1);

    // A fresh creation authorized against the open snapshot is denied and
    // audited against the granted one before dispatch; its claim is released.
    drain_gateway(&state).await;
    let decisions = audit_decisions(&scribe, tenant).len();
    let denied = race(&open, "fresh").await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(pending().await, 0, "the undispatched claim is released");
    assert_eq!(received("POST").await, 1, "no provider batch was created");
    drain_gateway(&state).await;
    let invocations = audit_decisions(&scribe, tenant)[decisions..]
        .iter()
        .filter(|(operation, _)| operation == "gateway.invoke")
        .map(|(_, outcome)| outcome.clone())
        .collect::<Vec<_>>();
    assert_eq!(invocations, ["allowed", "denied"]);

    // The completed replay is denied before its provider refresh.
    let replayed = race(&open, "replay").await;
    assert_eq!(replayed.status(), StatusCode::FORBIDDEN);
    assert_eq!(received("GET").await, 0, "no provider refresh was sent");

    // A deployment-scoped grant survives the same race.
    let allowed = race(&scoped, "scoped").await;
    let status = allowed.status();
    assert_eq!(status, StatusCode::OK, "{}", body_json(allowed).await);
    assert_eq!(received("POST").await, 2);
    assert_eq!(pending().await, 0);
    drain_gateway(&state).await;
}

/// Batch listing reads one bounded, grant-pruned page: batches of the
/// `granted` deployment `dep-b` lie before and between the batches of `dep-a`,
/// which no snapshot entry restricts, yet each page returns the right visible
/// batches, a usable `last_id`, and `has_more` after exactly one audited
/// decision per distinct listed model, never one for an unreachable model.
/// An exact model grant and an `all` grant see only `dep-a`; `all` beside a
/// `dep-b/b` grant and a `dep-b` deployment grant reach `dep-b` too; another
/// tenant's batch is never listed.
///
/// # Panics
///
/// Panics when a fixture fails, a page lists the wrong batches or `has_more`,
/// or the audited decision count differs.
#[tokio::test]
async fn gateway_batch_listing_is_one_bounded_pruned_read() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica(&fixture, Scripted::shared()).await,
    );
    GatewayAdministration::new(&state)
        .put_deployment(
            &admin(tenant),
            &ProviderDeploymentName::new("dep-b").expect("name"),
            serde_json::from_value(json!({
                "name": "dep-b",
                "adapter": {"openai_compatible": {"base_url": "https://acme.example/v1"}},
                "auth": "none",
                "capabilities": ["batches"],
                "access": "granted",
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let other = fixture
        .seed_additional_tenant("gateway-batch-list-other")
        .await
        .expect("other tenant");
    // Another tenant's newest `dep-a/a` batch 500.
    let mut conn = fixture.tenant_conn_for(other).await.expect("tenant conn");
    let foreign = GatewayBatchRow {
        batch_id: Uuid::from_u128(500),
        file_id: Uuid::from_u128(500),
        model: "dep-a/a".to_owned(),
        deployment: "dep".to_owned(),
        upstream_batch_id: None,
        batch: None,
    };
    assert!(
        claim_gateway_batch(&mut conn, &foreign, "500")
            .await
            .expect("claim")
    );
    assert!(
        record_gateway_batch(
            &mut conn,
            foreign.batch_id,
            "up-500",
            &json!({"id": "up-500", "object": "batch", "status": "completed"}),
        )
        .await
        .expect("record")
    );
    conn.commit().await.expect("foreign batch commits");
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    // Granted batches 401..=403 precede, and 101..=220 lie between, the
    // unrestricted batches 300, 250 and 50.
    let visible = [300_u128, 250, 50];
    for (id, served) in (101..=220)
        .chain(401..=403)
        .map(|id| (id, "dep-b/b"))
        .chain(visible.map(|id| (id, "dep-a/a")))
    {
        let row = GatewayBatchRow {
            batch_id: Uuid::from_u128(id),
            file_id: Uuid::from_u128(id),
            model: served.to_owned(),
            deployment: "dep".to_owned(),
            upstream_batch_id: None,
            batch: None,
        };
        assert!(
            claim_gateway_batch(&mut conn, &row, &id.to_string())
                .await
                .expect("claim")
        );
        assert!(
            record_gateway_batch(
                &mut conn,
                row.batch_id,
                &format!("up-{id}"),
                &json!({"id": format!("up-{id}"), "object": "batch", "status": "completed"}),
            )
            .await
            .expect("record")
        );
    }
    conn.commit().await.expect("batches commit");
    let list = |caller: Caller, after: Option<String>, limit: u32| {
        let state = state.clone();
        async move {
            let listed = routes::list_batches(
                State(state),
                Ok(wyrd_server_http::HttpCaller(caller)),
                Ok(axum::extract::Query(
                    wyrd_spec::gateway::openai::GatewayBatchListQuery {
                        after,
                        limit: Some(limit),
                    },
                )),
            )
            .await;
            assert_eq!(listed.status(), StatusCode::OK);
            body_json(listed).await
        }
    };
    let ids = |listed: &Value| {
        listed["data"]
            .as_array()
            .expect("data")
            .iter()
            .map(|batch| batch["id"].as_str().expect("id").to_owned())
            .collect::<Vec<_>>()
    };
    let public = |id: u128| format!("batch_{}", Uuid::from_u128(id).simple());
    let decisions = || async {
        // The invoke decision is staged on the gateway tracker, so it is
        // readable once that tracker drains.
        drain_gateway(&state).await;
        audit_decisions(&scribe, tenant).len()
    };

    let before = decisions().await;
    // An exact grant and an `all` grant page through `dep-a` alone.
    for (n, grant) in [(1, model_access("dep-a/a")), (2, open_access())] {
        let caller = invoker(tenant, n, [grant]);
        let first = list(caller.clone(), None, 2).await;
        assert_eq!(ids(&first), [public(300), public(250)], "{first}");
        assert_eq!(first["last_id"], public(250).as_str());
        assert_eq!(first["has_more"], true);
        let second = list(caller, first["last_id"].as_str().map(str::to_owned), 2).await;
        assert_eq!(ids(&second), [public(50)], "{second}");
        assert_eq!(second["has_more"], false);
    }
    assert_eq!(
        decisions().await,
        before + 4,
        "one decision for dep-a/a per page"
    );

    // `all` beside an exact `dep-b/b` grant reaches the granted batches too.
    let mixed = invoker(tenant, 3, [open_access(), model_access("dep-b/b")]);
    let page = list(mixed, None, 5).await;
    let expected = [403, 402, 401, 300, 250].map(public);
    assert_eq!(ids(&page), expected, "{page}");
    assert_eq!(page["has_more"], true);
    assert_eq!(
        decisions().await,
        before + 6,
        "one decision per listed model"
    );

    // A `dep-b` deployment grant reaches only `dep-b`.
    let scoped = invoker(
        tenant,
        4,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("dep-b").expect("name"),
        })],
    );
    let page = list(scoped, None, 3).await;
    assert_eq!(ids(&page), [403, 402, 401].map(public), "{page}");
    assert_eq!(page["has_more"], true);

    // Another tenant's newer batch never appears.
    let page = list(invoker(tenant, 5, [open_access()]), None, 100).await;
    assert_eq!(ids(&page), visible.map(public), "{page}");
    assert_eq!(page["has_more"], false);
    assert_eq!(decisions().await, before + 8);
    drain_gateway(&state).await;
}
