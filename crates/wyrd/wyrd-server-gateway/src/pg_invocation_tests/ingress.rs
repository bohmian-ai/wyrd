//! Public handlers over real HTTP dispatch: compatible provider onboarding,
//! model listing, media, and fallback overrides.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use super::*;

/// Builds one replica whose administration and snapshot loads share the
/// deployment `[kms]` facade `kms`, the shape a restarted or additional
/// process has when it boots with the same `[kms]` configuration.
///
/// # Panics
///
/// Panics when the replica's application state cannot be built on `fixture`.
async fn managed_replica(
    fixture: &PgFixture,
    kms: Option<Arc<wyrd_kms::WyrdKms>>,
    dispatch: impl Into<GatewayEngine>,
) -> GatewayState {
    let state = test_state(fixture).await;
    let state =
        state.with_owners_for_test(|owners| owners.auth.auth_mut_for_test().kms = kms.clone());
    serving(state.with_owners_for_test(|owners| {
        owners.gateway = gateway_over(dispatch, kms);
    }))
    .await
}

/// Native Chat answer of the onboarded provider, whitespace included.
const NATIVE_ANSWER: &str = "{ \"id\" : \"ds-1\", \"object\": \"chat.completion\", \"choices\": [],\n \"usage\": {\"prompt_tokens\": 4, \"completion_tokens\": 2, \"total_tokens\": 6} }";

/// Native streamed Chat answer of the onboarded provider.
const NATIVE_EVENTS: &str = "data: {\"id\":\"ds-2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"id\":\"ds-2\",\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1,\"total_tokens\":5}}\n\ndata: [DONE]\n\n";

/// The one frame a held provider sends before it keeps its stream open.
const HELD_FRAME: &str =
    "data: {\"id\":\"ds-3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"h\"}}]}\n\n";

/// One public inference route that takes a JSON body.
#[derive(Debug, Clone, Copy)]
enum JsonRoute {
    /// `POST /v1/chat/completions`.
    ChatCompletions,
    /// `POST /v1/responses`.
    Responses,
    /// `POST /v1/embeddings`.
    Embeddings,
    /// `POST /v1/images/generations`.
    ImageGenerations,
    /// `POST /v1/audio/speech`.
    AudioSpeech,
    /// `POST /v1/batches`.
    Batches,
}

impl JsonRoute {
    /// Calls this route's handler as `caller` with the decoded `body`.
    async fn call(
        self,
        state: &GatewayState,
        caller: wyrd_server_http::HttpCaller,
        body: Value,
    ) -> Response {
        let (state, caller) = (State(state.clone()), Ok(caller));
        let (headers, body) = (HeaderMap::new(), Ok(JsonBody::from(body)));
        match self {
            Self::ChatCompletions => {
                routes::chat_completions(state, caller, None, headers, body).await
            }
            Self::Responses => routes::responses(state, caller, None, headers, body).await,
            Self::Embeddings => routes::embeddings(state, caller, None, body).await,
            Self::ImageGenerations => routes::image_generations(state, caller, None, body).await,
            Self::AudioSpeech => routes::audio_speech(state, caller, None, body).await,
            Self::Batches => routes::create_batch(state, caller, headers, body).await,
        }
    }
}

/// A tenant whose `deepseek` provider was onboarded through administration,
/// over the local provider it dispatches to.
struct OnboardedProvider {
    /// Local provider receiving every dispatched call.
    upstream: MockServer,
    /// Replica serving the onboarded tenant.
    state: GatewayState,
    /// Captured call rows.
    scribe: Arc<RecordingScribe>,
    /// Tenant that onboarded the provider.
    tenant: DataTenantId,
    /// The tenant's administrator.
    admin: Caller,
    /// Caller granted only the `deepseek` deployment.
    caller: Caller,
    /// File the provider credential is read from.
    _secret: tempfile::NamedTempFile,
    /// Database the replica runs over, dropped last.
    _fixture: PgFixture,
}

/// Mounts the provider's Chat answers: a stream, a `429` for the `limited`
/// user, and the native answer for the provider's own credential.
async fn mount_chat_upstream(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(NATIVE_EVENTS, "text/event-stream"))
        .with_priority(1)
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"user": "limited"})))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_json(json!({"error": {"message": "slow down", "type": "rate_limit"}})),
        )
        .with_priority(1)
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer sk-deepseek"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(NATIVE_ANSWER, "application/json"))
        .mount(upstream)
        .await;
}

/// Chat body for `deepseek-chat` with the members of `extra` added.
///
/// # Panics
/// Panics when `extra` is not a JSON object.
fn chat_body(extra: &Value) -> Value {
    let mut body =
        json!({"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}]});
    body.as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());
    body
}

/// A buffered call of `operation` on `deepseek-chat` carrying `body`.
///
/// # Panics
/// Panics when the fixed model address stops parsing.
fn chat_call(operation: GatewayOperation, body: Value) -> GatewayCallRequest {
    GatewayCallRequest {
        operation,
        ingress: IngressDialect::OpenAi,
        model: model("deepseek/deepseek-chat"),
        fallback: None,
        body: body.into(),
        media: None,
        batch: None,
        deployment: None,
        stream: false,
        usage_bound: None,
        timeout: Duration::from_secs(10),
        subject: None,
        prompt_provider: None,
    }
}

/// A multipart form naming `deepseek-chat` with one small file under `file`.
fn audio_form(file: &str) -> (HeaderMap, axum::body::Bytes) {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
    );
    let mut body = b"--wyrd\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ndeepseek/deepseek-chat\r\n".to_vec();
    body.extend_from_slice(format!("--wyrd\r\nContent-Disposition: form-data; name=\"{file}\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes());
    body.extend_from_slice(&[0, 159, 146, 150]);
    body.extend_from_slice(b"\r\n--wyrd--\r\n");
    (headers, axum::body::Bytes::from(body))
}

/// A multipart Audio form holding `size` patterned bytes, with those bytes and
/// the form split into the chunks a client would upload.
///
/// # Panics
/// Panics when the byte pattern leaves its range.
fn chunked_audio_form(
    size: usize,
) -> (
    HeaderMap,
    Vec<u8>,
    Vec<Result<axum::body::Bytes, std::io::Error>>,
) {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
    );
    let file: Vec<u8> = (0..size)
        .map(|i| u8::try_from(i % 251).expect("below 251"))
        .collect();
    let mut body = b"--wyrd\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ndeepseek/deepseek-chat\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"big.wav\"\r\nContent-Type: audio/wav\r\n\r\n".to_vec();
    body.extend_from_slice(&file);
    body.extend_from_slice(b"\r\n--wyrd--\r\n");
    let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = body
        .chunks(64 * 1024)
        .map(|chunk| Ok(axum::body::Bytes::copy_from_slice(chunk)))
        .collect();
    (headers, file, chunks)
}

/// Builds one replica over `fixture` whose only credential binding reads
/// `secret` for the custom `deepseek` provider, with its captured rows.
///
/// # Panics
/// Panics when the gateway dispatch or the application state cannot be built.
async fn file_bound_replica(
    fixture: &PgFixture,
    secret: &std::path::Path,
) -> (GatewayState, Arc<RecordingScribe>) {
    let tenant = fixture.data_tenant_id();
    let state = test_state(fixture).await.with_owners_for_test(|owners| {
        owners.settings.limits.audio_upload_bytes = 3 * 1024 * 1024;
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
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(state);
    let state = serving(state).await;
    capture_metadata(&state, tenant).await;
    (state, scribe)
}

impl OnboardedProvider {
    /// Starts the provider and onboards it for a new tenant: one credential, a
    /// deployment listing two models, and one without an allowlist.
    ///
    /// # Panics
    /// Panics when a fixture or an administration write fails.
    async fn start() -> Self {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let upstream = MockServer::start().await;
        mount_chat_upstream(&upstream).await;
        let secret = tempfile::NamedTempFile::new().expect("secret file");
        std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
        let (state, scribe) = file_bound_replica(&fixture, secret.path()).await;
        let caller = invoker(
            tenant,
            7,
            [Permission::gateway_invoke(GatewayAccess::Deployment {
                deployment: ProviderDeploymentName::new("deepseek").expect("name"),
            })],
        );
        let provider = Self {
            upstream,
            state,
            scribe,
            tenant,
            admin: admin(tenant),
            caller,
            _secret: secret,
            _fixture: fixture,
        };
        provider.onboard().await;
        provider
    }

    /// Stores the credential and both deployments through administration.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn onboard(&self) {
        let gateway = GatewayAdministration::new(&self.state);
        gateway
            .put_credential(
                &self.admin,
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
            &self.admin,
            &ProviderDeploymentName::new("deepseek").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", self.upstream.uri())}},
                "auth": {"bearer": {"credential": "deepseek-key"}},
                "models": ["deepseek-chat", "deepseek-reasoner"],
                "capabilities": ["chat_completions", "responses", "embeddings", "images", "audio"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
        gateway
        .put_deployment(
            &self.admin,
            &ProviderDeploymentName::new("deepseek-any").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek-any",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", self.upstream.uri())}},
                "auth": {"bearer": {"credential": "deepseek-key"}},
                "capabilities": ["chat_completions"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment without an allowlist stores");
    }

    /// The granted caller as the HTTP layer hands it to a handler.
    fn http_caller(&self) -> wyrd_server_http::HttpCaller {
        wyrd_server_http::HttpCaller(self.caller.clone())
    }

    /// Deploys `name` on a new provider that sends [`HELD_FRAME`] and holds the
    /// stream, returning its listener and the task that reports its closing.
    ///
    /// # Panics
    /// Panics when the provider cannot listen or the deployment is refused.
    async fn held_stream(
        &self,
        name: &str,
    ) -> (Arc<tokio::net::TcpListener>, tokio::task::JoinHandle<bool>) {
        let (port, upstream, _, listener) = held_upstream(HELD_FRAME).await;
        GatewayAdministration::new(&self.state)
            .put_deployment(
                &self.admin,
                &ProviderDeploymentName::new(name).expect("name"),
                serde_json::from_value(json!({
                    "name": name,
                    "adapter": {"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}},
                    "auth": {"bearer": {"credential": "deepseek-key"}},
                    "capabilities": ["chat_completions"],
                }))
                .expect("deployment decodes"),
            )
            .await
            .expect("deployment stores");
        (listener, upstream)
    }

    /// Opens a public Chat stream on deployment `name` with open access.
    async fn open_stream(&self, name: &str) -> Response {
        routes::chat_completions(
            State(self.state.clone()),
            Ok(wyrd_server_http::HttpCaller(invoker(
                self.tenant,
                7,
                [open_access()],
            ))),
            None,
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "model": format!("{name}/{name}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))),
        )
        .await
    }

    /// An unpriced call reaches the provider under its own credential alone, returns
    /// its exact bytes, and is accounted.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn answers_natively(&self) {
        let response = GatewayInvocation::new(&self.state)
            .invoke(
                &self.caller,
                chat_call(GatewayOperation::ChatCompletions, chat_body(&json!({}))),
            )
            .await
            .expect("unpriced compatible call completes");
        assert_eq!(response.status, 200);
        assert!(
            matches!(&response.body, ResponseBody::Json(raw) if raw.get() == NATIVE_ANSWER),
            "native answer bytes are preserved: {:?}",
            response.body
        );
        let received = self.upstream.received_requests().await.expect("recording");
        assert_eq!(received.len(), 1);
        let sent: Value = serde_json::from_slice(&received[0].body).expect("json");
        assert_eq!(
            sent,
            json!({"model": "deepseek-chat", "messages": [{"role": "user", "content": "hi"}]})
        );
        assert!(
            received[0]
                .headers
                .keys()
                .all(|name| !name.as_str().starts_with("wyrd-")),
            "only provider authentication reaches the provider"
        );
        drain_gateway(&self.state).await;
        let row = captured(&self.scribe, response.call_id);
        assert!(
            row["outcome"] == "succeeded" && row["usage"].is_array(),
            "{row}"
        );
    }

    /// Streamed events reach the caller unchanged, and the stream is accounted once
    /// it ends.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn streams_natively(&self) {
        let streaming = routes::chat_completions(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            HeaderMap::new(),
            Ok(JsonBody::from(chat_body(&json!({"stream": true})))),
        )
        .await;
        assert_eq!(streaming.status(), StatusCode::OK);
        assert_eq!(
            streaming.headers()["content-type"],
            "text/event-stream",
            "streamed answers are server-sent events"
        );
        let relayed = axum::body::to_bytes(streaming.into_body(), usize::MAX)
            .await
            .expect("stream reads");
        assert_eq!(relayed, NATIVE_EVENTS.as_bytes());

        let response = GatewayInvocation::new(&self.state)
            .invoke(
                &self.caller,
                GatewayCallRequest {
                    stream: true,
                    ..chat_call(
                        GatewayOperation::ChatCompletions,
                        chat_body(&json!({"stream": true})),
                    )
                },
            )
            .await
            .expect("streamed call opens");
        let ResponseBody::Events(mut stream) = response.body else {
            panic!("event stream expected: {:?}", response.body);
        };
        while stream.recv().await.is_some() {}
        // Dropping the stream hands it off, as the response body does in
        // production; the streamed call is then accounted and captured after the
        // relay reports usage, on tracked gateway work.
        drop(stream);
        drain_gateway(&self.state).await;
        let row = captured(&self.scribe, response.call_id);
        assert_eq!(row["outcome"], "succeeded", "{row}");
        assert_eq!(
            row["usage"],
            json!([amount("input_tokens", 4), amount("output_tokens", 1)]),
            "{row}"
        );
    }

    /// Responses streams and ordered embeddings return unchanged.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn serves_responses_and_embeddings(&self) {
        // Responses and embeddings share the public handler: native answers return
        // unchanged and a streamed Responses call is a terminated event stream.
        let responses_events = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":2,\"output_tokens\":3,\"total_tokens\":5}}}\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(responses_events, "text/event-stream"),
            )
            .mount(&self.upstream)
            .await;
        let embedded = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.5]},{"object":"embedding","index":1,"embedding":[0.25]}],"model":"deepseek-chat","usage":{"prompt_tokens":2,"total_tokens":2}}"#;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_partial_json(
                json!({"input": ["b", "a"], "dimensions": 1}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_raw(embedded, "application/json"))
            .mount(&self.upstream)
            .await;
        let streamed_responses = routes::responses(
        State(self.state.clone()),
        Ok(self.http_caller()), None,
        HeaderMap::new(),
        Ok(JsonBody::from(json!({"model": "deepseek/deepseek-chat", "input": "hi", "max_output_tokens": 8, "stream": true}))),
    )
    .await;
        assert_eq!(streamed_responses.status(), StatusCode::OK);
        let relayed = axum::body::to_bytes(streamed_responses.into_body(), usize::MAX)
            .await
            .expect("responses stream reads");
        assert_eq!(relayed, responses_events.as_bytes());
        let embeddings = routes::embeddings(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            Ok(JsonBody::from(
                json!({"model": "deepseek/deepseek-chat", "input": ["b", "a"], "dimensions": 1}),
            )),
        )
        .await;
        assert_eq!(embeddings.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(embeddings.into_body(), usize::MAX)
                .await
                .expect("embeddings read"),
            embedded.as_bytes(),
            "ordered embeddings return unchanged"
        );
        let dispatched = self
            .upstream
            .received_requests()
            .await
            .expect("recording")
            .len();
        let zero = routes::embeddings(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            Ok(JsonBody::from(
                json!({"model": "deepseek/deepseek-chat", "input": "a", "dimensions": 0}),
            )),
        )
        .await;
        assert_eq!(zero.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(zero).await["error"]["param"], "dimensions");
        assert_eq!(
            self.upstream
                .received_requests()
                .await
                .expect("recording")
                .len(),
            dispatched,
            "invalid embeddings never dispatch"
        );
    }

    /// Responses bodies reach the provider as sent, extensions included.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn round_trips_responses(&self) {
        // Responses decodes its shared contract: the text shorthand and the item
        // array both reach the provider exactly as sent, with unmodeled extensions.
        let items = json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]);
        for input in [json!("hi"), items] {
            let sent = json!({"model": "deepseek/deepseek-chat", "input": input, "truncation": "auto", "metadata": {"k": "v"}, "stream": true});
            let answered = routes::responses(
                State(self.state.clone()),
                Ok(self.http_caller()),
                None,
                HeaderMap::new(),
                Ok(JsonBody::from(sent.clone())),
            )
            .await;
            assert_eq!(answered.status(), StatusCode::OK, "{input}");
            axum::body::to_bytes(answered.into_body(), usize::MAX)
                .await
                .expect("responses stream reads");
            let requests = self.upstream.received_requests().await.expect("recording");
            let received: Value =
                serde_json::from_slice(&requests.last().expect("dispatched").body).expect("json");
            let mut expected = sent;
            expected["model"] = json!("deepseek-chat");
            assert_eq!(received, expected, "the Responses body round-trips");
        }
    }

    /// Every JSON family refuses a missing or mistyped required member with the
    /// stable error envelope before dispatch.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn refuses_invalid_bodies(&self) {
        let model_name = "deepseek/deepseek-chat";
        let cases: [(JsonRoute, Value, &str); 8] = [
            (
                JsonRoute::ChatCompletions,
                json!({"model": model_name}),
                "messages",
            ),
            (
                JsonRoute::ChatCompletions,
                json!({"model": 7, "messages": []}),
                "body",
            ),
            (JsonRoute::Responses, json!({"model": model_name}), "input"),
            (
                JsonRoute::Responses,
                json!({"model": model_name, "input": 7}),
                "body",
            ),
            (JsonRoute::Embeddings, json!({"model": model_name}), "input"),
            (
                JsonRoute::ImageGenerations,
                json!({"model": model_name}),
                "prompt",
            ),
            (
                JsonRoute::AudioSpeech,
                json!({"model": model_name, "input": "hi"}),
                "voice",
            ),
            (
                JsonRoute::Batches,
                json!({"endpoint": "/v1/chat/completions", "completion_window": "24h"}),
                "input_file_id",
            ),
        ];
        let dispatched = self
            .upstream
            .received_requests()
            .await
            .expect("recording")
            .len();
        for (route, body, param) in cases {
            let refused = route
                .call(&self.state, self.http_caller(), body.clone())
                .await;
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{body}");
            let envelope = body_json(refused).await;
            assert_eq!(envelope["error"]["param"], param, "{body}: {envelope}");
            assert_eq!(
                envelope["error"]["type"], "invalid_request_error",
                "{envelope}"
            );
        }
        assert_eq!(
            self.upstream
                .received_requests()
                .await
                .expect("recording")
                .len(),
            dispatched,
            "invalid bodies never dispatch"
        );
    }

    /// The model list shows each caller exactly the listed models it may invoke.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn lists_invocable_models(&self) {
        // The model list shows each caller exactly the listed models it may
        // invoke. `deepseek-any` has no allowlist, so it lists nothing even for a
        // caller that may invoke it.
        let any = Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek-any").expect("name"),
        });
        for (listing, expected) in [
            (
                self.caller.clone(),
                &["deepseek-chat", "deepseek-reasoner"][..],
            ),
            (
                invoker(self.tenant, 8, [open_access()]),
                &["deepseek-chat", "deepseek-reasoner"],
            ),
            (
                invoker(self.tenant, 9, [model_access("deepseek/deepseek-chat")]),
                &["deepseek-chat"],
            ),
            (
                invoker(
                    self.tenant,
                    10,
                    [model_access("deepseek/deepseek-reasoner")],
                ),
                &["deepseek-reasoner"],
            ),
            (invoker(self.tenant, 11, [any]), &[]),
            (invoker(self.tenant, 12, [model_access("dep-a/a")]), &[]),
        ] {
            let data: Vec<Value> = expected
            .iter()
            .map(|model| {
                json!({"id": format!("deepseek/{model}"), "object": "model", "created": 0, "owned_by": "deepseek"})
            })
            .collect();
            assert_eq!(
                body_json(
                    routes::models(
                        State(self.state.clone()),
                        Ok(wyrd_server_http::HttpCaller(listing)),
                    )
                    .await
                )
                .await,
                json!({"object": "list", "data": data})
            );
        }
    }

    /// Images and Audio answers keep their bytes and content type.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn serves_media(&self) {
        // Images and Audio: JSON answers return unchanged, binary and text answers
        // keep their content type, forms reach the provider with their files, and
        // a form missing its required file never dispatches.
        let image = r#"{"created":1,"data":[{"b64_json":"aGk="}],"usage":{"input_tokens":3,"output_tokens":7,"total_tokens":10}}"#;
        Mock::given(method("POST"))
            .and(path("/v1/images/generations"))
            .and(body_partial_json(json!({"model": "deepseek-chat"})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(image, "application/json"))
            .mount(&self.upstream)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![255_u8, 0, 1], "audio/mpeg"))
            .mount(&self.upstream)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("hello", "text/plain"))
            .mount(&self.upstream)
            .await;
        let generated = routes::image_generations(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            Ok(JsonBody::from(
                json!({"model": "deepseek/deepseek-chat", "prompt": "a cat"}),
            )),
        )
        .await;
        assert_eq!(generated.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(generated.into_body(), usize::MAX)
                .await
                .expect("image reads"),
            image.as_bytes()
        );
        let spoken = routes::audio_speech(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            Ok(JsonBody::from(
                json!({"model": "deepseek/deepseek-chat", "input": "hi", "voice": "alloy"}),
            )),
        )
        .await;
        assert_eq!(spoken.status(), StatusCode::OK);
        assert_eq!(spoken.headers()["content-type"], "audio/mpeg");
        assert_eq!(
            axum::body::to_bytes(spoken.into_body(), usize::MAX)
                .await
                .expect("audio reads")
                .as_ref(),
            [255_u8, 0, 1]
        );
    }

    /// A transcription form reaches the provider with its file and native model.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn serves_transcription(&self) {
        let (headers, body) = audio_form("file");
        let transcribed = routes::audio_transcriptions(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            headers,
            Body::from(body),
        )
        .await;
        assert_eq!(transcribed.status(), StatusCode::OK);
        assert_eq!(transcribed.headers()["content-type"], "text/plain");
        let requests = self.upstream.received_requests().await.expect("recording");
        let sent = &requests.last().expect("transcription dispatched").body;
        assert!(
            sent.windows(4).any(|window| window == [0, 159, 146, 150])
                && String::from_utf8_lossy(sent)
                    .contains("name=\"model\"\r\n\r\ndeepseek-chat\r\n"),
            "the form reaches the provider with its file and native model"
        );
    }

    /// Audio uploads stream under their own bound, and refused uploads never
    /// dispatch.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn bounds_audio_uploads(&self) {
        // Audio uploads stream past the general body limit under their own bound:
        // a 2 MiB file arrives in chunks and reaches the provider byte for byte,
        // while an upload over the Audio bound or a body that breaks mid-upload
        // is refused before any provider request.
        let (headers, file, chunks) = chunked_audio_form(2 * 1024 * 1024);
        assert!(
            file.len() > self.state.settings.limits.body_bytes,
            "the upload exceeds the general limit"
        );
        let streamed = routes::audio_transcriptions(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            headers,
            Body::from_stream(futures_util::stream::iter(chunks)),
        )
        .await;
        assert_eq!(streamed.status(), StatusCode::OK);
        let requests = self.upstream.received_requests().await.expect("recording");
        let sent = &requests
            .last()
            .expect("streamed transcription dispatched")
            .body;
        let header_end = sent
            .windows(18)
            .position(|window| window == b"filename=\"big.wav\"")
            .and_then(|at| {
                sent[at..]
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|end| at + end + 4)
            })
            .expect("file part header");
        let received = sent
            .get(header_end..header_end + file.len())
            .expect("whole file");
        assert_eq!(received.len(), file.len());
        assert_eq!(
            Sha256::digest(received),
            Sha256::digest(&file),
            "the file arrives intact"
        );
        let dispatched = requests.len();
        let (headers, _, chunks) = chunked_audio_form(4 * 1024 * 1024);
        let oversized = routes::audio_transcriptions(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            headers,
            Body::from_stream(futures_util::stream::iter(chunks)),
        )
        .await;
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let (headers, _, mut chunks) = chunked_audio_form(1024 * 1024);
        chunks.truncate(4);
        chunks.push(Err(std::io::Error::other("caller went away")));
        let broken = routes::audio_translations(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            headers,
            Body::from_stream(futures_util::stream::iter(chunks)),
        )
        .await;
        assert_eq!(broken.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            self.upstream
                .received_requests()
                .await
                .expect("recording")
                .len(),
            dispatched,
            "oversized and broken Audio uploads never dispatch"
        );
        let (headers, body) = audio_form("mask");
        let missing = routes::image_edits(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            headers,
            Ok(body),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(missing).await["error"]["param"], "image");
        assert_eq!(
            self.upstream
                .received_requests()
                .await
                .expect("recording")
                .len(),
            dispatched,
            "an edit without an image never dispatches"
        );
    }

    /// A provider refusal keeps its status and body, and an unrepresentable or
    /// undeclared operation never dispatches.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn refuses_before_dispatch(&self) {
        let limited = routes::chat_completions(
            State(self.state.clone()),
            Ok(self.http_caller()),
            None,
            HeaderMap::new(),
            Ok(JsonBody::from(chat_body(&json!({"user": "limited"})))),
        )
        .await;
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            body_json(limited).await,
            json!({"error": {"message": "slow down", "type": "rate_limit"}})
        );

        let dispatched = self
            .upstream
            .received_requests()
            .await
            .expect("recording")
            .len();
        let unrepresentable = GatewayInvocation::new(&self.state)
            .invoke(
                &self.caller,
                chat_call(
                    GatewayOperation::ChatCompletions,
                    chat_body(&json!({"stream": true})),
                ),
            )
            .await
            .expect_err("a body stream member must match the call");
        assert!(
            matches!(&unrepresentable, WyrdError::GatewayInvalidRequest { details, .. } if details["field"] == "stream"),
            "{unrepresentable:?}"
        );
        let undeclared = GatewayInvocation::new(&self.state)
            .invoke(
                &self.caller,
                chat_call(
                    GatewayOperation::Batches,
                    json!({"model": "deepseek/deepseek-chat", "input_file_id": "f"}),
                ),
            )
            .await
            .expect_err("batches are not declared");
        assert!(
            matches!(undeclared, WyrdError::GatewayModelUnavailable { .. }),
            "{undeclared:?}"
        );
        assert_eq!(
            self.upstream
                .received_requests()
                .await
                .expect("recording")
                .len(),
            dispatched,
            "rejections never dispatch"
        );
    }

    /// Dropping a public stream aborts the provider connection and settles the
    /// tenant's only concurrent call once with unknown usage.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn settles_dropped_stream(&self) {
        // A provider that sends one frame and then holds the stream open: dropping
        // the public body aborts its connection, and the call is still accounted
        // with unknown usage because no terminal usage arrived.
        let gateway = GatewayAdministration::new(&self.state);
        // One concurrent call: only its settlement admits the drained stream below.
        drain_gateway(&self.state).await;
        gateway
            .put_governance(
                &self.admin,
                serde_json::from_value(json!({
                    "limits": [{"subject": "tenant", "target": "all", "concurrent_calls": 1}],
                    "budgets": [], "pricing": [], "unknown_cost": "allow_unpriced",
                }))
                .expect("governance decodes"),
            )
            .await
            .expect("governance stores");
        let (listener, hanging) = self.held_stream("deepseek-hang").await;
        let dropped = self.open_stream("deepseek-hang").await;
        assert_eq!(dropped.status(), StatusCode::OK);
        let mut body = dropped.into_body().into_data_stream();
        let first = futures_util::StreamExt::next(&mut body)
            .await
            .expect("one frame")
            .expect("frame reads");
        assert_eq!(first, HELD_FRAME.as_bytes());
        drop(body);
        assert!(
            hanging.await.expect("upstream task"),
            "dropping the public body closes the upstream connection"
        );
        // Accounting and capture run after the relay ends, on the gateway task
        // tracker that shutdown drain waits for: once it drains, the row is present.
        drain_gateway(&self.state).await;
        let rows = self.scribe.calls();
        let settled: Vec<Value> = rows
            .iter()
            .cloned()
            .map(Value::Object)
            .filter(|row| row["requested_model"]["deployment"] == "deepseek-hang")
            .collect();
        let [row] = settled.as_slice() else {
            panic!("drained accounting captures the dropped stream's call once: {rows:?}")
        };
        assert_eq!(row["attempt_count"], 1, "{row}");
        assert!(
            row.get("usage").is_none(),
            "a dropped stream's usage is unknown: {row}"
        );
        assert_eq!(row["outcome"], "cancelled", "{row}");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "nothing replays the dropped stream through drain"
        );
    }

    /// Drain ends an open stream with the terminal error frame and admits no call.
    ///
    /// # Panics
    /// Panics when one of those expectations fails.
    async fn drains_open_stream(&self) {
        // Drain: an open public stream ends with the terminal error frame and
        // `[DONE]` and closes its self.upstream, and new calls are refused before any
        // dispatch.
        let (_, draining) = self.held_stream("deepseek-drain").await;
        let opened = self.open_stream("deepseek-drain").await;
        assert_eq!(opened.status(), StatusCode::OK);
        let mut body = opened.into_body().into_data_stream();
        let first = futures_util::StreamExt::next(&mut body)
            .await
            .expect("one frame")
            .expect("frame reads");
        assert_eq!(first, HELD_FRAME.as_bytes());
        self.state.shutdown_token.cancel();
        let mut rest = Vec::new();
        while let Some(chunk) = futures_util::StreamExt::next(&mut body).await {
            rest.extend_from_slice(&chunk.expect("terminated stream reads cleanly"));
        }
        let rest = String::from_utf8(rest).expect("utf-8");
        assert!(
            rest.contains("WYRD_SERVER_503_SERVICE_UNAVAILABLE")
                && rest.ends_with("data: [DONE]\n\n"),
            "{rest}"
        );
        assert!(
            draining.await.expect("upstream task"),
            "drain closes the upstream connection"
        );
        let dispatched = self
            .upstream
            .received_requests()
            .await
            .expect("recording")
            .len();
        let refused = self.open_stream("deepseek-chat").await;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body_json(refused).await["error"]["code"] == "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
            "a draining server admits no call"
        );
        assert_eq!(
            self.upstream
                .received_requests()
                .await
                .expect("recording")
                .len(),
            dispatched,
            "drain dispatches nothing new"
        );
        drain_gateway(&self.state).await;
    }
}

/// A tenant onboards a DeepSeek-like `OpenAI`-compatible provider through
/// administration alone: an ordinary unpriced call reaches the local provider
/// authenticated only by the provider credential and is accounted, a provider
/// refusal keeps its status and body, native answer bytes and streamed events
/// reach the caller unchanged with the stream accounted once it ends, an
/// unrepresentable request or an undeclared operation fails before dispatch,
/// and dropping a public stream after one frame aborts the upstream connection
/// while the call and attempt are still accounted once with unknown usage and
/// return the tenant's only concurrent call.
///
/// # Panics
///
/// Panics when the Postgres fixture, administration, or provider fixtures fail,
/// or when a call, stream, refusal, rejection, or accounting assertion differs.
#[tokio::test]
async fn gateway_onboards_compatible_provider_at_runtime() {
    let provider = OnboardedProvider::start().await;
    provider.answers_natively().await;
    provider.streams_natively().await;
    provider.serves_responses_and_embeddings().await;
    provider.round_trips_responses().await;
    provider.refuses_invalid_bodies().await;
    provider.lists_invocable_models().await;
    provider.serves_media().await;
    provider.serves_transcription().await;
    provider.bounds_audio_uploads().await;
    provider.refuses_before_dispatch().await;
    provider.settles_dropped_stream().await;
    provider.drains_open_stream().await;
}

/// One public inference ingress that reads the `wyrd-gateway-fallback`
/// header, with the built-in deployments that serve it.
#[derive(Debug, Clone, Copy)]
enum FallbackIngress {
    /// `POST /v1/chat/completions` served by `openai`.
    ChatCompletions,
    /// `POST /v1/responses` served by `openai`.
    Responses,
    /// `POST /v1/messages` served by `anthropic`.
    AnthropicMessages,
    /// `POST /v1beta/models/{deployment}/{model}:generateContent` served by `gemini`.
    GeminiGenerateContent,
}

impl FallbackIngress {
    /// Every ingress the header applies to.
    const ALL: [Self; 4] = [
        Self::ChatCompletions,
        Self::Responses,
        Self::AnthropicMessages,
        Self::GeminiGenerateContent,
    ];

    /// Model name of this ingress's deployment `suffix`; `a` always fails
    /// upstream and `b` always answers.
    fn model(self, suffix: &str) -> String {
        let family = match self {
            Self::ChatCompletions | Self::Responses => "gpt",
            Self::AnthropicMessages => "claude",
            Self::GeminiGenerateContent => "gemini",
        };
        format!("{family}-{suffix}")
    }

    /// Address of deployment `suffix`, which serves the model of its own name.
    ///
    /// # Panics
    /// Panics when the fixed names stop forming a valid address.
    fn model_ref(self, suffix: &str) -> ModelRef {
        model(&self.address(suffix))
    }

    /// `<deployment>/<model>` address of deployment `suffix`.
    fn address(self, suffix: &str) -> String {
        let name = self.model(suffix);
        format!("{name}/{name}")
    }

    /// Calls this ingress's handler for model `a` with `headers`.
    ///
    /// # Panics
    /// Panics when this ingress address names no deployment.
    async fn call(
        self,
        state: &GatewayState,
        caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
        headers: HeaderMap,
    ) -> Response {
        let state = State(state.clone());
        let requested = self.address("a");
        let messages = json!([{"role": "user", "content": "hi"}]);
        match self {
            Self::ChatCompletions => {
                let body = json!({"model": requested, "messages": messages});
                routes::chat_completions(state, caller, None, headers, Ok(JsonBody::from(body)))
                    .await
            }
            Self::Responses => {
                let body = json!({"model": requested, "input": "hi"});
                routes::responses(state, caller, None, headers, Ok(JsonBody::from(body))).await
            }
            Self::AnthropicMessages => {
                let body = json!({"model": requested, "max_tokens": 8, "messages": messages});
                crate::ingress::anthropic_messages(
                    state,
                    caller,
                    None,
                    headers,
                    Ok(JsonBody::from(body)),
                )
                .await
            }
            Self::GeminiGenerateContent => {
                let body = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
                crate::ingress::gemini_generate_content(
                    state,
                    caller,
                    None,
                    axum::extract::Path(
                        requested
                            .split_once('/')
                            .map(|(deployment, model)| {
                                (deployment.to_owned(), format!("{model}:generateContent"))
                            })
                            .expect("a gateway address names its deployment"),
                    ),
                    axum::extract::RawQuery(None),
                    headers,
                    Ok(JsonBody::from(body)),
                )
                .await
            }
        }
    }

    /// Stable Wyrd code of this ingress's error envelope `body`.
    fn code(self, body: &Value) -> Value {
        match self {
            Self::ChatCompletions | Self::Responses | Self::AnthropicMessages => {
                body["error"]["code"].clone()
            }
            Self::GeminiGenerateContent => body["error"]["details"][0]["reason"].clone(),
        }
    }
}

/// Mounts the upstream answers of every [`FallbackIngress`]: each `a` model
/// refuses retryably with `503` and each `b` model answers.
async fn mount_fallback_upstream(upstream: &MockServer) {
    let chat = json!({"id": "c-1", "object": "chat.completion", "choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}});
    let response = json!({"id": "r-1", "object": "response", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}});
    let message = json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-b", "content": [], "stop_reason": "end_turn", "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}});
    let generated = json!({"candidates": [], "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2}});
    let refused = ResponseTemplate::new(503)
        .set_body_json(json!({"error": {"message": "overloaded", "type": "server_error"}}));
    for (route, answer) in [
        ("/v1/chat/completions", chat),
        ("/v1/responses", response),
        ("/v1/messages", message),
    ] {
        let family = if route == "/v1/messages" {
            "claude"
        } else {
            "gpt"
        };
        Mock::given(method("POST"))
            .and(path(route))
            .and(body_partial_json(json!({"model": format!("{family}-a")})))
            .respond_with(refused.clone())
            .mount(upstream)
            .await;
        Mock::given(method("POST"))
            .and(path(route))
            .and(body_partial_json(json!({"model": format!("{family}-b")})))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-a:generateContent"))
        .respond_with(refused)
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-b:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(generated))
        .mount(upstream)
        .await;
}

/// Encodes `candidates` as a `wyrd-gateway-fallback` header map.
///
/// # Panics
/// Panics when the override cannot be serialized or its unpadded base64url
/// encoding is not a valid header value; both hold for every model reference.
fn fallback_headers(candidates: &[ModelRef]) -> HeaderMap {
    let fallback = GatewayFallbackOverride {
        candidates: candidates.to_vec(),
    };
    let value = fallback.to_header_value().expect("override encodes");
    let mut headers = HeaderMap::new();
    headers.insert(
        FALLBACK_HEADER,
        value.parse().expect("base64url is a header value"),
    );
    headers
}

/// Builds a replica whose built-in providers all dispatch to `upstream`, each
/// with one `a` and one `b` deployment and no tenant fallback.
///
/// # Panics
/// Panics when the replica cannot be built or an administration write fails.
async fn fallback_replica(fixture: &PgFixture, upstream: &MockServer) -> GatewayState {
    let tenant = fixture.data_tenant_id();
    let root = url::Url::parse(&upstream.uri()).expect("mock url");
    let mut openai = root.clone();
    openai.set_path("/v1");
    let dispatch = wyrd_gateway::HttpProviderDispatch::new(
        skald_providers::EndpointPolicy::new(false),
        wyrd_gateway::BuiltinEndpoints {
            openai: Some(openai),
            anthropic: Some(root.clone()),
            gemini: Some(root.clone()),
            vertex: Some(root.clone()),
            jev: Some(root),
            ..wyrd_gateway::BuiltinEndpoints::default()
        },
    )
    .expect("gateway dispatch builds");
    let state = managed_replica(fixture, Some(seeded_kms(1, &[])), dispatch).await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    for (provider, auth, capabilities, served) in [
        (
            "openai",
            json!({"bearer": {"credential": "openai-key"}}),
            json!(["chat_completions", "responses"]),
            "gpt",
        ),
        (
            "anthropic",
            json!({"api_key_header": {"header": "x-api-key", "credential": "anthropic-key"}}),
            json!(["chat_completions"]),
            "claude",
        ),
        (
            "gemini",
            json!({"api_key_header": {"header": "x-goog-api-key", "credential": "gemini-key"}}),
            json!(["chat_completions"]),
            "gemini",
        ),
    ] {
        let credential = format!("{provider}-key");
        gateway
            .put_credential(
                &admin,
                &ProviderCredentialName::new(&credential).expect("credential name"),
                serde_json::from_value(json!({
                    "name": credential,
                    "provider": provider,
                    "source": {"managed_secret": {"secret": "sk-upstream"}},
                }))
                .expect("credential decodes"),
            )
            .await
            .expect("credential stores");
        for suffix in ["a", "b"] {
            let name = format!("{served}-{suffix}");
            gateway
                .put_deployment(
                    &admin,
                    &ProviderDeploymentName::new(&name).expect("name"),
                    serde_json::from_value(json!({
                        "name": name,
                        "adapter": provider,
                        "auth": auth,
                        "capabilities": capabilities,
                    }))
                    .expect("deployment decodes"),
                )
                .await
                .expect("deployment stores");
        }
    }
    gateway
        .put_governance(
            &admin,
            serde_json::from_value(json!({
                "limits": [], "budgets": [], "pricing": [], "unknown_cost": "allow_unpriced",
            }))
            .expect("governance decodes"),
        )
        .await
        .expect("governance stores");
    state
}

/// Whether any of `requests` named model `name` in its path or body.
fn reached(requests: &[Request], name: &str) -> bool {
    requests.iter().any(|request| {
        request.url.path().contains(name)
            || serde_json::from_slice::<Value>(&request.body)
                .is_ok_and(|body| body["model"] == name)
    })
}

/// `ingress` reaches model `b` only when the header names it.
///
/// # Panics
/// Panics when a status or a dispatched model differs.
async fn assert_fallback_applies(
    ingress: FallbackIngress,
    state: &GatewayState,
    upstream: &MockServer,
    caller: &Caller,
) {
    let b = ingress.model("b");
    let earlier = upstream.received_requests().await.expect("recording").len();
    let unmodified = ingress
        .call(
            state,
            Ok(wyrd_server_http::HttpCaller(caller.clone())),
            HeaderMap::new(),
        )
        .await;
    assert_ne!(unmodified.status(), StatusCode::OK, "{ingress:?}");
    let requests = upstream.received_requests().await.expect("recording");
    assert!(
        !reached(&requests[earlier..], &b),
        "{ingress:?}: without the header only tenant policy applies"
    );

    let overridden = ingress
        .call(
            state,
            Ok(wyrd_server_http::HttpCaller(caller.clone())),
            fallback_headers(&[ingress.model_ref("b")]),
        )
        .await;
    let status = overridden.status();
    assert_eq!(
        status,
        StatusCode::OK,
        "{ingress:?} {}",
        body_json(overridden).await
    );
    let requests = upstream.received_requests().await.expect("recording");
    assert!(
        reached(&requests[earlier..], &b),
        "{ingress:?}: the override reaches b"
    );
}

/// `ingress` refuses every invalid header before dispatch, after
/// authentication.
///
/// # Panics
/// Panics when a status, an envelope or a dispatch count differs.
async fn assert_fallback_refused(
    ingress: FallbackIngress,
    state: &GatewayState,
    upstream: &MockServer,
    caller: &Caller,
) {
    let encode = |document: Value| URL_SAFE_NO_PAD.encode(document.to_string());
    let requested = json!({"deployment": ingress.model("a"), "model": ingress.model("a")});
    let refused = [
        ("malformed", vec!["%%%".to_owned()]),
        ("empty value", vec![String::new()]),
        ("repeated", {
            let value = fallback_headers(&[ingress.model_ref("b")])[FALLBACK_HEADER]
                .to_str()
                .expect("ascii")
                .to_owned();
            vec![value.clone(), value]
        }),
        ("oversized", vec!["A".repeat(8 * 1024 + 1)]),
        ("empty list", vec![encode(json!({"candidates": []}))]),
        (
            "self-referential",
            vec![encode(json!({"candidates": [requested]}))],
        ),
    ];
    for (case, values) in refused {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(FALLBACK_HEADER, value.parse().expect("header value"));
        }
        let dispatched = upstream.received_requests().await.expect("recording").len();
        let answer = ingress
            .call(
                state,
                Ok(wyrd_server_http::HttpCaller(caller.clone())),
                headers,
            )
            .await;
        assert_eq!(
            answer.status(),
            StatusCode::BAD_REQUEST,
            "{ingress:?} {case}"
        );
        let body = body_json(answer).await;
        assert_eq!(
            ingress.code(&body),
            "WYRD_GATEWAY_400_INVALID_REQUEST",
            "{ingress:?} {case}: {body}"
        );
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("fallback")),
            "{ingress:?} {case}: {body}"
        );
        if matches!(
            ingress,
            FallbackIngress::ChatCompletions | FallbackIngress::Responses
        ) {
            assert_eq!(body["error"]["param"], "fallback", "{ingress:?} {case}");
        }
        assert_eq!(
            upstream.received_requests().await.expect("recording").len(),
            dispatched,
            "{ingress:?} {case}: a refused header dispatches nothing"
        );
    }

    let unauthenticated = ingress
        .call(
            state,
            Err(WyrdErrorResponse::from(WyrdError::Unauthenticated {
                message: "missing token".to_owned(),
                details: json!({}),
            })),
            fallback_headers(&[]),
        )
        .await;
    assert_eq!(
        unauthenticated.status(),
        StatusCode::UNAUTHORIZED,
        "{ingress:?}: authentication precedes the header"
    );
}

/// Proves every public inference ingress consumes `wyrd-gateway-fallback`.
///
/// Without the header a failing model gets only tenant policy, which has no
/// fallback, so nothing reaches model `b`. With an override naming `b` the
/// call completes on `b`, and no provider ever sees the header. A malformed,
/// empty, repeated, oversized, empty-list, or self-referential value is
/// refused with `WYRD_GATEWAY_400_INVALID_REQUEST` naming `fallback` and
/// dispatches nothing, and authentication is reported before the header.
///
/// # Panics
/// Panics when the fixture, administration, a status, an envelope, or an
/// upstream expectation fails.
#[tokio::test]
async fn public_ingress_fallback_override() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let upstream = MockServer::start().await;
    mount_fallback_upstream(&upstream).await;
    let state = fallback_replica(&fixture, &upstream).await;
    let caller = invoker(fixture.data_tenant_id(), 11, [open_access()]);
    for ingress in FallbackIngress::ALL {
        assert_fallback_applies(ingress, &state, &upstream, &caller).await;
        assert_fallback_refused(ingress, &state, &upstream, &caller).await;
    }

    let requests = upstream.received_requests().await.expect("recording");
    assert!(
        requests
            .iter()
            .all(|request| !request.headers.contains_key(FALLBACK_HEADER)),
        "the header never reaches a provider"
    );
    drain_gateway(&state).await;
}
