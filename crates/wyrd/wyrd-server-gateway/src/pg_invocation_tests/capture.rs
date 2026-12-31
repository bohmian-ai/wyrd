//! Captured call records and payload objects.

use super::*;

/// Proves capture follows the admitted policy without changing the call:
/// `Disabled` still records its metadata row and attempt span, `Metadata`
/// writes one row plus one span per attempt, the row naming the admitting
/// request, and a pod reaching no Scribe drops capture while the call still
/// answers.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(10));

    let (disabled, scribe) = crate::state::test_support::attach_recording_scribe(
        replica(&fixture, dispatch.clone()).await,
    );
    warm(&disabled, [tenant]).await;
    dispatch.push(Step::Return(completed(100, 50)));
    let response = GatewayInvocation::new(&disabled)
        .invoke(&caller, call())
        .await
        .expect("disabled call completes");
    drain_gateway(&disabled).await;
    assert_eq!(
        scribe.rows(),
        2,
        "a disabled call records its metadata row and attempt span"
    );
    let row = self::captured(&scribe, response.call_id);
    assert!(
        row["usage"].is_array(),
        "the disabled row carries accounting"
    );

    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Metadata,
                payload_fields: BTreeSet::new(),
            },
        )
        .await
        .expect("metadata policy stores");

    let (captured, scribe) = crate::state::test_support::attach_recording_scribe(
        replica(&fixture, dispatch.clone()).await,
    );
    warm(&captured, [tenant]).await;
    dispatch.push(Step::Return(failed(1000, 0)));
    dispatch.push(Step::Return(completed(100, 50)));
    let response = GatewayInvocation::new(&captured)
        .invoke(&caller, call())
        .await
        .expect("captured call completes");
    drain_gateway(&captured).await;
    let received = scribe.received();
    assert_eq!(
        scribe.rows(),
        3,
        "one call row and two attempt spans deliver"
    );
    let mut tables = received
        .iter()
        .map(|frame| frame.table.as_str())
        .collect::<Vec<_>>();
    tables.sort_unstable();
    assert_eq!(
        tables,
        ["bifrost.gateway.calls", "bifrost.traces.spans"],
        "one call frame and one span frame deliver"
    );
    assert!(received.iter().all(|frame| frame.tenant == tenant));
    let row = self::captured(&scribe, response.call_id);
    assert_eq!(
        row["request_id"],
        caller.request_id.as_str(),
        "the row names the admitting request"
    );
    assert!(
        row["usage"].is_array(),
        "the captured row carries the call's accounting"
    );

    let unavailable = replica(&fixture, dispatch.clone()).await;
    warm(&unavailable, [tenant]).await;
    dispatch.push(Step::Return(completed(100, 50)));
    let answered = GatewayInvocation::new(&unavailable)
        .invoke(&caller, call())
        .await
        .expect("a pod reaching no Scribe never fails the call");
    assert_eq!(answered.status, 200);
    drain_gateway(&unavailable).await;
}

/// Stores a payload capture policy recording request and response content.
///
/// # Panics
/// Panics when the policy does not store.
async fn capture_payload(state: &GatewayState, tenant: DataTenantId) {
    GatewayAdministration::new(state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([
                    GatewayPayloadField::Request,
                    GatewayPayloadField::Response,
                ]),
            },
        )
        .await
        .expect("payload policy stores");
}

/// While every reservable Scribe outbox slot is held, normal and bound calls
/// under a payload policy, and one under a metadata policy, still dispatch,
/// settle their exact spend, and write their rows through ordinary staging.
///
/// Admission that waited for a slot would outlive each call's deadline, since
/// the slots are held until every call has answered and settled.
///
/// # Panics
/// Panics when a call is refused, its spend or row is missing, or a loss is
/// counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_capture_pressure_preserves_dispatch_and_spend() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica(&fixture, dispatch.clone()).await,
    );
    configure(
        &state,
        tenant,
        json!([]),
        daily_budget("1"),
        "allow_unpriced",
    )
    .await;
    capture_payload(&state, tenant).await;
    let caller = invoker(tenant, 1, [open_access()]);
    let reservable = wyrd_server_outbox::SCRIBE_CAPACITY * wyrd_runtime::outbox::RESERVED_SHARE.0
        / wyrd_runtime::outbox::RESERVED_SHARE.1;
    let held = state
        .bifrost
        .scribe_outbox()
        .reserve(reservable)
        .expect("every reservable slot is held");
    let call = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(2));

    dispatch.push(Step::Return(completed(100, 50)));
    let normal = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("a normal call needs no capture slot");
    dispatch.push(Step::Return(completed(100, 50)));
    let bound = GatewayInvocation::new(&state)
        .bounded(tokio::time::Instant::now() + Duration::from_secs(2))
        .run(&caller, call(), &CancellationToken::new())
        .await
        .expect("a bound call needs no capture slot");
    capture_metadata(&state, tenant).await;
    dispatch.push(Step::Return(completed(100, 50)));
    let metadata = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("a metadata call needs no capture slot");

    assert_eq!(
        [normal.status, bound.status, metadata.status],
        [200, 200, 200]
    );
    assert_eq!(dispatch.seen(), ["dep-a", "dep-a", "dep-a"]);
    settle_gateway_tasks(&state).await;
    let health = state.gateway.recorder().health(tenant);
    assert_eq!((health.staged, health.dropped), (3, 0));
    drain_gateway(&state).await;
    drop(held);
    for call_id in [normal.call_id, bound.call_id, metadata.call_id] {
        assert_cost(&row_cost(&captured(&scribe, call_id)), "0.0006");
    }
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.0018").expect("cost")
    );
}

/// Ordinary staging loss under a payload policy affects only the calling
/// tenant's recording health, never dispatch, refusal, or settlement, and
/// recording resumes once the writer drains.
///
/// # Panics
/// Panics if the writer never stalls, a dropped call is recorded, another
/// tenant's health moves, or accounting changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_ordinary_capture_saturation() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let other = fixture
        .seed_additional_tenant("gateway-capture-other")
        .await
        .expect("other tenant");
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    for (tenant, amount) in [(tenant, "0.02"), (other, "1")] {
        configure(
            &state,
            tenant,
            json!([]),
            daily_budget(amount),
            "allow_unpriced",
        )
        .await;
        capture_payload(&state, tenant).await;
    }
    dispatch.push(Step::Return(completed(100, 50)));
    GatewayInvocation::new(&state)
        .invoke(
            &invoker(other, 1, [open_access()]),
            request("dep-a/a", Some((1000, 500)), Duration::from_secs(2)),
        )
        .await
        .expect("the other tenant's call completes");
    drain_gateway(&state).await;
    let hold = Arc::new(wyrd_server_outbox::EncodingHold::default());
    let scribe = Arc::new(RecordingScribe::default());
    let mut owners = state.into_owners_for_test();
    Arc::get_mut(&mut owners.bifrost)
        .expect("unshared shell")
        .replace_scribe_outbox_for_test(hold.stalled_outbox(scribe.clone()));
    owners.auth = owners
        .auth
        .rebound_for_test(&owners.postgres, owners.bifrost.scribe_outbox());
    let state = GatewayState::from_owners_for_test(owners);
    let caller = invoker(tenant, 1, [open_access()]);
    let gateway = GatewayInvocation::new(&state);
    let call = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(2));
    let recorder = state.gateway.recorder();
    let unaffected = recorder.health(other);
    assert_eq!(unaffected.staged + unaffected.dropped, 1);
    let other_spend = day_spend(&fixture, other).await;
    let mut calls = 0;
    while state.bifrost.scribe_outbox().pending() < 8 && calls < 8 {
        dispatch.push(Step::Return(completed(100, 50)));
        gateway.invoke(&caller, call()).await.expect("fill staging");
        settle_gateway_tasks(&state).await;
        calls += 1;
    }
    let stalled = tokio::time::timeout(Duration::from_secs(5), async {
        while hold.started() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    if stalled.is_err() {
        hold.release();
        panic!("no encoding entered the blocked writer");
    }
    let before = recorder.health(tenant);
    let pending = state.bifrost.scribe_outbox().pending();
    for _ in 0..2 {
        dispatch.push(Step::Return(completed(100, 50)));
    }
    let normal = gateway.invoke(&caller, call()).await;
    let bound = GatewayInvocation::new(&state)
        .bounded(tokio::time::Instant::now() + Duration::from_secs(2))
        .run(&caller, call(), &CancellationToken::new())
        .await;
    settle_gateway_tasks(&state).await;
    let dispatched = recorder.health(tenant);
    let over = gateway
        .invoke(
            &caller,
            request("dep-a/a", Some((10000, 5000)), Duration::from_secs(2)),
        )
        .await;
    settle_gateway_tasks(&state).await;
    hold.release();
    let normal = normal.expect("saturation cannot refuse a normal call");
    let bound = bound.expect("saturation cannot refuse a bound call");
    assert_eq!([normal.status, bound.status], [200, 200]);
    assert_eq!(pending, 8, "ordinary staging was full");
    assert!(matches!(over, Err(WyrdError::GatewayBudgetExceeded { .. })));
    assert_eq!(
        dispatch.seen().len(),
        calls + 3,
        "every call but the refusal reached the provider"
    );
    drain_gateway(&state).await;
    let after = recorder.health(tenant);
    assert_eq!(
        dispatched.dropped,
        before.dropped + 2,
        "two lost successful calls"
    );
    assert_eq!(after.dropped, dispatched.dropped + 1, "one lost refusal");
    assert_eq!(after.staged, before.staged);
    assert_eq!(after.last_drop_reason.as_deref(), Some("shed"));
    assert_eq!(recorder.health(other), unaffected);
    let lost = [normal.call_id, bound.call_id].map(|id| id.as_uuid().to_string());
    assert!(
        scribe
            .calls()
            .iter()
            .all(|row| lost.iter().all(|id| row["call_id"] != *id))
    );
    let cost = format!("0.{:04}", 6 * (calls + 2));
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse(&cost).expect("cost")
    );
    assert_eq!(day_spend(&fixture, other).await, other_spend);
    dispatch.push(Step::Return(completed(100, 50)));
    let resumed = gateway.invoke(&caller, call()).await.expect("recovered");
    drain_gateway(&state).await;
    captured(&scribe, resumed.call_id);
    assert_eq!(recorder.health(tenant).staged, after.staged + 1);
}

/// Proves the captured payload object's whole lifecycle under Revision 14:
/// a selected binary answer is persisted and resolvable byte-identically,
/// repeated identical content converges on one object, retrieval requires both
/// grants and audits every verdict, an absent, lifecycle-expired, or foreign
/// object returns one stable not-found outcome while its Bifrost reference
/// remains, replaced bytes and catalog or storage outages return the stable
/// unavailable error without a locator, deleting the object refunds none of
/// the calls' provider spend, and a storage failure drops the capture
/// without touching the call.
///
/// # Panics
///
/// Panics when a call fails, bytes differ, a retrieval verdict or status
/// differs, a locator is exposed, or a dropped capture publishes a row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_payload_objects_are_authorized_convergent_and_stable_when_expired() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica_with_fixture_catalog(&fixture, dispatch.clone()).await;
    // A report-only budget keeps the tenant's provider spend without
    // requiring a cost bound.
    let budget = json!([{"subject": "tenant", "target": "all", "period": "calendar_day_utc",
        "amount": "100", "currency": "USD", "on_exhaustion": "allow_and_report"}]);
    configure(&state, tenant, json!([]), budget, "allow_unpriced").await;
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let caller = invoker(tenant, 1, [open_access()]);
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(state);
    let invocation = GatewayInvocation::new(&state);
    for _ in 0..2 {
        dispatch.push(Step::Return(media_completed(PAYLOAD_OBJECT_BYTES)));
        invocation
            .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
            .await
            .expect("the captured call completes");
    }
    drain_gateway(&state).await;
    let spent = day_spend(&fixture, tenant).await;
    assert_eq!(
        spent,
        GatewayCost::parse("0.0012").expect("cost"),
        "both priced calls are spent"
    );

    let digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(PAYLOAD_OBJECT_BYTES))
    );
    let published = scribe.published();
    assert!(
        published.contains(&digest),
        "the row carries the typed reference: {published}"
    );
    assert!(
        !published.contains("captured-object-bytes"),
        "no captured bytes reach Bifrost: {published}"
    );
    // The inventory row below records the object's path for the platform;
    // every other row, the call record included, carries no locator.
    let records: String = scribe
        .received()
        .iter()
        .filter(|frame| frame.table != wyrd_server_outbox::ScribeTable::Objects.fqn())
        .map(|frame| String::from_utf8_lossy(&frame.ipc).into_owned())
        .collect();
    assert!(
        !records.contains("payload-objects") && !records.contains(&tenant.to_string()),
        "no storage path or backend locator reaches a record: {records}"
    );

    let path = object_path(tenant, &digest).expect("the digest derives a key");
    // The inventory records physical writes, not calls: a call that finds the
    // identical bytes already stored writes nothing and adds no fact, while
    // two calls that both find the object absent both write it. Whatever the
    // interleaving, every fact is a completed write of the one object, at one
    // backend and path and its exact length, by one of the calls.
    let mut intakes = Vec::new();
    for frame in scribe
        .received()
        .iter()
        .filter(|frame| frame.table == wyrd_server_outbox::ScribeTable::Objects.fqn())
    {
        assert_eq!(
            frame.tenant, tenant,
            "the inventory row is the tenant's own"
        );
        for batch in
            arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(frame.ipc.clone()), None)
                .expect("the inventory stream opens")
        {
            use arrow::array::{Array as _, AsArray as _};
            let batch = batch.expect("the inventory batch decodes");
            let text = |name: &str, row: usize| {
                let column = batch
                    .column_by_name(name)
                    .expect("column")
                    .as_string::<i32>();
                column.is_valid(row).then(|| column.value(row).to_owned())
            };
            let sizes = batch
                .column_by_name("size_bytes")
                .expect("size column")
                .as_primitive::<arrow::datatypes::Int64Type>();
            for row in 0..batch.num_rows() {
                intakes.push((
                    text("origin", row),
                    (text("backend", row), text("storage_path", row)),
                    text("state", row),
                    sizes.value(row),
                    text(bifrost_oracle::tables::storage::INTAKE_ID, row),
                ));
            }
        }
    }
    assert!(
        !intakes.is_empty(),
        "the stored object is a completed inventory fact: {intakes:?}"
    );
    let locations: BTreeSet<_> = intakes.iter().map(|intake| intake.1.clone()).collect();
    assert_eq!(
        locations.len(),
        1,
        "every fact names the one physical object: {intakes:?}"
    );
    for (origin, (_, stored), state, size, identity) in &intakes {
        assert_eq!(origin.as_deref(), Some("gateway_capture"));
        assert_eq!(stored.as_deref(), Some(path.full.as_str()));
        assert_eq!(state.as_deref(), Some("completed"));
        assert_eq!(
            *size,
            i64::try_from(PAYLOAD_OBJECT_BYTES.len()).expect("fits")
        );
        assert!(
            identity.as_deref().is_some_and(|id| id.ends_with(&digest)),
            "a fact's intake is the call that wrote the digest: {identity:?}"
        );
    }
    let parent = path.full.rsplit_once('/').expect("the key has a parent").0;
    let prefix = wyrd_storage::tenant_path::validate(parent, tenant).expect("the prefix validates");
    assert_eq!(
        state
            .storage
            .list_objects(&prefix)
            .await
            .expect("objects list")
            .len(),
        1,
        "two calls carrying identical bytes converge on one stored object"
    );

    let table = TableRef::new(BifrostNamespace::Gateway, "calls");
    let catalog = state.bifrost.catalog().expect("catalog");
    // The recording Scribe stands in for the pod's own, so nothing registered
    // the capture destination; register it here so the retrieval path resolves
    // the same table a real tenant has.
    catalog
        .ensure_builtin(
            tenant,
            bifrost_oracle::tables::builtin_table("gateway", "calls").expect("built-in table"),
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("the calls table registers");
    let table_uid = catalog
        .table_uid(&table, tenant)
        .await
        .expect("a lookup resolves the registered table without provisioning");
    let scoped = Permission {
        resource: Resource::BifrostQuery,
        action: Action::Read,
        scope: table.permission_scope(&table_uid),
    };
    let fetch = |caller: Caller, digest: String| {
        let state = state.clone();
        async move {
            routes::gateway_payload_object(
                State(state),
                wyrd_server_http::HttpCaller(caller),
                axum::extract::Path((serde::de::IgnoredAny, digest)),
            )
            .await
        }
    };
    let status = |result: Result<axum::response::Response, WyrdErrorResponse>| {
        result.expect_err("refused").into_response().status()
    };
    let unavailable = |result: Result<axum::response::Response, WyrdErrorResponse>| async move {
        let response = result.expect_err("refused").into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("problem reads");
        let body = String::from_utf8_lossy(&body).into_owned();
        assert!(
            !body.contains("payload-objects") && !body.contains(&tenant.to_string()),
            "no storage locator is exposed: {body}"
        );
    };
    let reader = invoker(
        tenant,
        2,
        [Permission::gateway_payload_read(), scoped.clone()],
    );
    let response = fetch(reader.clone(), digest.clone())
        .await
        .expect("an authorized reader retrieves the object");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads");
    assert_eq!(
        bytes.as_ref(),
        PAYLOAD_OBJECT_BYTES,
        "retrieval is byte-identical"
    );

    state
        .storage
        .put_object(
            &path,
            b"replaced-object-bytes".to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the stored bytes are replaced under the digest key");
    unavailable(fetch(reader.clone(), digest.clone()).await).await;
    state
        .storage
        .put_object(
            &path,
            PAYLOAD_OBJECT_BYTES.to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the original bytes are restored");
    let foreign_bytes = b"another-tenant-object-bytes";
    let foreign_digest = format!("sha256:{}", hex::encode(Sha256::digest(foreign_bytes)));
    state
        .storage
        .put_object(
            &object_path(
                fixture
                    .seed_additional_tenant("payload-foreign")
                    .await
                    .expect("another tenant seeds"),
                &foreign_digest,
            )
            .expect("the digest derives a key"),
            foreign_bytes.to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("another tenant's object is stored");
    assert_eq!(
        status(fetch(reader.clone(), foreign_digest).await),
        StatusCode::NOT_FOUND,
        "another tenant's object is concealed as absent"
    );

    assert_eq!(
        status(
            fetch(
                invoker(tenant, 3, [Permission::gateway_payload_read()]),
                digest.clone()
            )
            .await
        ),
        StatusCode::FORBIDDEN,
        "table-scoped query access is required as well"
    );
    assert_eq!(
        status(fetch(invoker(tenant, 4, [scoped.clone()]), digest.clone()).await),
        StatusCode::FORBIDDEN,
        "tenant-wide payload read is required as well"
    );
    assert_eq!(
        status(fetch(reader.clone(), format!("sha256:{}", "b".repeat(64))).await),
        StatusCode::NOT_FOUND,
        "an object that was never captured is simply absent"
    );

    state
        .storage
        .delete_object(&path)
        .await
        .expect("the bucket lifecycle expires the object");
    assert_eq!(
        status(fetch(reader.clone(), digest.clone()).await),
        StatusCode::NOT_FOUND,
        "an expired object returns the same stable not-found outcome"
    );
    assert_eq!(
        day_spend(&fixture, tenant).await,
        spent,
        "deleting the captured object refunds no provider spend"
    );
    assert!(
        published.contains(&digest),
        "the Bifrost reference outlives the object it names"
    );
    let wyrd_storage::settings::BackendConfig::Local { root } = state.storage.backend_config()
    else {
        panic!("the test replica stores locally");
    };
    let unreadable = root.join(&path.full);
    std::os::unix::fs::symlink(&unreadable, &unreadable)
        .expect("a self-referencing link makes the object unreadable");
    unavailable(fetch(reader.clone(), digest.clone()).await).await;
    std::fs::remove_file(&unreadable).expect("the unreadable link is removed");
    let owner = fixture.superuser_pool().expect("superuser pool");
    sqlx::query("ALTER TABLE vala.bifrost_tables RENAME TO bifrost_tables_offline")
        .execute(&owner)
        .await
        .expect("the catalog table goes offline");
    // A node that already resolved the table keeps serving it from its
    // registration cache, so the outage is observed by a replica that has not.
    let cold = replica_with_fixture_catalog(&fixture, dispatch.clone()).await;
    unavailable(
        routes::gateway_payload_object(
            State(cold),
            wyrd_server_http::HttpCaller(reader.clone()),
            axum::extract::Path((serde::de::IgnoredAny, digest.clone())),
        )
        .await,
    )
    .await;
    sqlx::query("ALTER TABLE vala.bifrost_tables_offline RENAME TO bifrost_tables")
        .execute(&owner)
        .await
        .expect("the catalog table is restored");

    drain_gateway(&state).await;
    let decisions = audit_decisions(&scribe, tenant);
    let retrievals = decisions
        .iter()
        .filter(|(operation, _)| operation == "gateway.payload_object.get")
        .collect::<Vec<_>>();
    assert!(
        retrievals
            .iter()
            .any(|(_, outcome)| outcome.eq_ignore_ascii_case("allowed")),
        "every allowed retrieval is audited: {decisions:?}"
    );
    assert!(
        retrievals
            .iter()
            .any(|(_, outcome)| outcome.eq_ignore_ascii_case("denied")),
        "every denied retrieval is audited: {decisions:?}"
    );

    let failing = replica(&fixture, dispatch.clone()).await;
    warm(&failing, [tenant]).await;
    failing
        .storage
        .put_object(
            &prefix,
            b"not a directory".to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the blocker writes where the object directory must go");
    let (failing, unpublished) = crate::state::test_support::attach_recording_scribe(failing);
    dispatch.push(Step::Return(media_completed(PAYLOAD_OBJECT_BYTES)));
    let unaffected = GatewayInvocation::new(&failing)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("unavailable storage never fails the call");
    drain_gateway(&failing).await;
    assert!(
        matches!(&unaffected.body, ResponseBody::Media(answer) if answer.bytes == PAYLOAD_OBJECT_BYTES),
        "the caller's answer is unchanged"
    );
    assert_eq!(
        unpublished.calls().len(),
        1,
        "unavailable payload storage still stages the call's metadata"
    );
    assert!(
        !unpublished.published().contains("sha256:"),
        "the metadata row references no unstored object"
    );
}

/// Proves selected generated speech reaches the governed object store: the
/// caller receives the relayed bytes unchanged, the published row carries one
/// typed reference, the object is byte-identical and retrievable through both
/// grants, and speech whose response is unselected keeps no object.
///
/// # Panics
///
/// Panics when a fixture fails, a call fails, bytes differ, the reference or
/// object is missing, or unselected speech is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_selected_speech_persists_one_retrievable_object() {
    const SPOKEN: &[u8] = b"ID3\x04spoken-speech-bytes";
    const UNSELECTED: &[u8] = b"ID3\x04unselected-speech-bytes";
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    for (voice, bytes) in [("alloy", SPOKEN), ("echo", UNSELECTED)] {
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .and(body_partial_json(json!({"voice": voice})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(bytes.to_vec(), "audio/mpeg"))
            .mount(&upstream)
            .await;
    }
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica_with_fixture_catalog(
            &fixture,
            wyrd_gateway::HttpProviderDispatch::new(
                skald_providers::EndpointPolicy::new(false),
                wyrd_gateway::BuiltinEndpoints::default(),
            )
            .expect("gateway dispatch builds"),
        )
        .await,
    );
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("speech").expect("name"),
            serde_json::from_value(json!({
                "name": "speech",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": "none",
                "capabilities": ["audio"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let capture = |fields: BTreeSet<GatewayPayloadField>| {
        let gateway = &gateway;
        let admin = &admin;
        async move {
            gateway
                .put_capture(
                    admin,
                    GatewayCapturePolicyWrite {
                        mode: GatewayCaptureMode::Payload,
                        payload_fields: fields,
                    },
                )
                .await
                .expect("payload policy stores");
        }
    };
    let speak = |voice: &'static str| {
        let state = state.clone();
        async move {
            let response = routes::audio_speech(
                State(state),
                Ok(wyrd_server_http::HttpCaller(invoker(
                    tenant,
                    1,
                    [open_access()],
                ))),
                None,
                Ok(JsonBody::from(
                    json!({"model": "speech/speech", "input": "hi", "voice": voice}),
                )),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("audio reads")
        }
    };

    capture(BTreeSet::from([GatewayPayloadField::Request])).await;
    assert_eq!(speak("echo").await.as_ref(), UNSELECTED);
    capture(BTreeSet::from([GatewayPayloadField::Response])).await;
    assert_eq!(
        speak("alloy").await.as_ref(),
        SPOKEN,
        "caller bytes are unchanged"
    );
    drain_gateway(&state).await;

    let digest_of = |bytes: &[u8]| format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
    let digest = digest_of(SPOKEN);
    let published = scribe.published();
    assert!(published.contains(&digest), "{published}");
    assert!(!published.contains("spoken-speech-bytes"), "{published}");
    let unselected = object_path(tenant, &digest_of(UNSELECTED)).expect("key derives");
    assert!(
        matches!(
            state.storage.get_object(&unselected).await,
            Err(wyrd_storage::StorageError::ObjectNotFound { .. })
        ),
        "unselected speech keeps no object"
    );

    let table = TableRef::new(BifrostNamespace::Gateway, "calls");
    let catalog = state.bifrost.catalog().expect("catalog");
    catalog
        .ensure_builtin(
            tenant,
            bifrost_oracle::tables::builtin_table("gateway", "calls").expect("built-in table"),
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("the calls table registers");
    let table_uid = catalog
        .table_uid(&table, tenant)
        .await
        .expect("the registered table resolves");
    let reader = invoker(
        tenant,
        2,
        [
            Permission::gateway_payload_read(),
            Permission {
                resource: Resource::BifrostQuery,
                action: Action::Read,
                scope: table.permission_scope(&table_uid),
            },
        ],
    );
    let response = routes::gateway_payload_object(
        State(state.clone()),
        wyrd_server_http::HttpCaller(reader),
        axum::extract::Path((serde::de::IgnoredAny, digest)),
    )
    .await
    .expect("an authorized reader retrieves the speech object");
    assert_eq!(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads")
            .as_ref(),
        SPOKEN,
        "the stored speech is byte-identical"
    );
}

/// Proves captured generated speech keeps its memory charge from the relay's
/// clean end until the capture settles: while its object read is parked the
/// bytes stay counted against process memory; a failed payload store drops the
/// payload, stages the metadata row, and returns the charge, and an unparked
/// capture stages its row with
/// the outbox taking the charge over, so process memory returns to its
/// starting use once delivered, never charged twice or left behind.
///
/// # Panics
///
/// Panics when a fixture fails, a call fails, the captured bytes go uncounted
/// while storage holds them, a row's staging differs, or any charge outlives
/// the drained capture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn captured_speech_stays_charged_until_its_capture_settles() {
    use wyrd_runtime::resources::Workload;
    let spoken = vec![7_u8; 64 * 1024];
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(spoken.clone(), "audio/mpeg"))
        .mount(&upstream)
        .await;
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica_with_fixture_catalog(
            &fixture,
            wyrd_gateway::HttpProviderDispatch::new(
                skald_providers::EndpointPolicy::new(false),
                wyrd_gateway::BuiltinEndpoints::default(),
            )
            .expect("gateway dispatch builds"),
        )
        .await,
    );
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("speech").expect("name"),
            serde_json::from_value(json!({
                "name": "speech",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": "none",
                "capabilities": ["audio"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    gateway
        .put_capture(
            &admin,
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(&spoken)));
    let wyrd_storage::settings::BackendConfig::Local { root } = state.storage.backend_config()
    else {
        panic!("the test replica stores locally");
    };
    let fifo = root.join(
        &object_path(tenant, &digest)
            .expect("the digest derives a key")
            .full,
    );
    std::fs::create_dir_all(fifo.parent().expect("the key has a parent")).expect("parent creates");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "the parked object path is a FIFO");
    let workloads = state.resources.workloads().clone();
    let memory = state.resources.memory().clone();
    let speak = || {
        let state = state.clone();
        let spoken = spoken.clone();
        async move {
            let response = routes::audio_speech(
                State(state),
                Ok(wyrd_server_http::HttpCaller(invoker(
                    tenant,
                    1,
                    [open_access()],
                ))),
                None,
                Ok(JsonBody::from(
                    json!({"model": "speech/speech", "input": "hi", "voice": "alloy"}),
                )),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let delivered = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("audio reads");
            assert_eq!(
                delivered.as_ref(),
                spoken.as_slice(),
                "caller bytes are unchanged"
            );
        }
    };
    drain_gateway(&state).await;
    let idle = memory.used();

    speak().await;
    // The capture's object read blocks opening the FIFO until a writer opens
    // it, so the capture cannot settle and its charge must still be held.
    assert!(
        memory.used() - idle >= spoken.len() as u64,
        "captured speech stays charged while storage holds it"
    );
    // Opening the write end returns once the read has opened the FIFO; the
    // read then finds no stored bytes and the capture fails its storage.
    let path = fifo.clone();
    tokio::task::spawn_blocking(move || {
        drop(
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .expect("the FIFO opens"),
        );
    })
    .await
    .expect("the writer opens");
    drain_gateway(&state).await;
    assert_eq!(
        scribe.calls().len(),
        1,
        "a failed payload store still stages the call's metadata"
    );
    assert!(
        !scribe.published().contains(&digest),
        "the metadata row references no unstored object"
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    assert_eq!(
        memory.used(),
        idle,
        "the dropped capture returns its charge"
    );

    std::fs::remove_file(&fifo).expect("the parked path is removed");
    speak().await;
    drain_gateway(&state).await;
    assert!(
        scribe.published().contains(&digest),
        "the stored capture stages its row"
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    assert_eq!(
        memory.used(),
        idle,
        "the delivered row's charge, taken over once, returns"
    );
}

/// A binary answer whose record finds no staging space stores no object, so
/// nothing is retained that no row references, and the same content is stored
/// with its row once space returns.
///
/// # Panics
/// Panics when a call fails, a shed record leaves an object, or the recovered
/// call's object or row is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shed_binary_capture_stores_no_object() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica_with_fixture_catalog(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    capture_payload(&state, tenant).await;
    drain_gateway(&state).await;
    let hold = Arc::new(wyrd_server_outbox::EncodingHold::default());
    let scribe = Arc::new(RecordingScribe::default());
    let mut owners = state.into_owners_for_test();
    Arc::get_mut(&mut owners.bifrost)
        .expect("unshared shell")
        .replace_scribe_outbox_for_test(hold.stalled_outbox(scribe.clone()));
    owners.auth = owners
        .auth
        .rebound_for_test(&owners.postgres, owners.bifrost.scribe_outbox());
    let state = GatewayState::from_owners_for_test(owners);
    let caller = invoker(tenant, 1, [open_access()]);
    let digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(PAYLOAD_OBJECT_BYTES))
    );
    let wyrd_storage::settings::BackendConfig::Local { root } = state.storage.backend_config()
    else {
        panic!("the test replica stores locally");
    };
    let object = root.join(
        &object_path(tenant, &digest)
            .expect("the digest derives a key")
            .full,
    );
    let call = async |answer| {
        dispatch.push(Step::Return(answer));
        let answered = GatewayInvocation::new(&state)
            .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
            .await
            .expect("saturation never fails the call");
        settle_gateway_tasks(&state).await;
        answered.call_id
    };
    for _ in 0..8 {
        call(completed(100, 50)).await;
    }
    let full = state.bifrost.scribe_outbox().pending();
    let before = state.gateway.recorder().health(tenant);
    call(media_completed(PAYLOAD_OBJECT_BYTES)).await;
    let after = state.gateway.recorder().health(tenant);
    let stored = object.exists();
    hold.release();
    assert_eq!(full, 8, "ordinary staging was full");
    assert_eq!(
        (after.staged, after.dropped),
        (before.staged, before.dropped + 1)
    );
    assert_eq!(after.last_drop_reason.as_deref(), Some("shed"));
    assert!(!stored, "a shed record stores no object");

    drain_gateway(&state).await;
    let recorded = call(media_completed(PAYLOAD_OBJECT_BYTES)).await;
    drain_gateway(&state).await;
    captured(&scribe, recorded);
    assert!(scribe.published().contains(&digest));
    assert_eq!(
        std::fs::read(&object).expect("the recorded object is stored"),
        PAYLOAD_OBJECT_BYTES
    );
}

/// Proves post-response capture work is bounded by the admitted call's
/// absolute deadline. With the captured object's storage read parked on a
/// FIFO, the call still answers, its payload is dropped once as
/// unavailable when the deadline passes, only the metadata row is staged,
/// and the capture task ends so tracked gateway work drains while the dependency is still
/// parked.
///
/// # Panics
///
/// Panics when a call fails, a parked capture outlives the call's deadline,
/// or a row is delivered.
#[tokio::test]
async fn gateway_capture_work_ends_at_the_call_deadline() {
    let recorder = SeriesRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica_with_fixture_catalog(&fixture, dispatch.clone()).await,
    );
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let deadline = Duration::from_millis(500);
    let dropped = "wyrd_gateway_capture_total{outcome=unavailable}";

    // Object get: the selected answer's object path is a FIFO no writer opens.
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(PAYLOAD_OBJECT_BYTES))
    );
    let wyrd_storage::settings::BackendConfig::Local { root } = state.storage.backend_config()
    else {
        panic!("the test replica stores locally");
    };
    let fifo = root.join(
        &object_path(tenant, &digest)
            .expect("the digest derives a key")
            .full,
    );
    std::fs::create_dir_all(fifo.parent().expect("the key has a parent")).expect("parent creates");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "the parked object path is a FIFO");
    dispatch.push(Step::Return(media_completed(PAYLOAD_OBJECT_BYTES)));
    let answered = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, deadline))
        .await
        .expect("a parked object read never fails the call");
    assert!(
        matches!(&answered.body, ResponseBody::Media(answer) if answer.bytes == PAYLOAD_OBJECT_BYTES),
        "the caller's answer is unchanged"
    );
    drain_gateway(&state).await;
    assert_eq!(
        scribe.calls().len(),
        1,
        "the call's metadata row is still staged"
    );
    assert!(
        !scribe.published().contains(&digest),
        "the metadata row references no unstored object"
    );
    assert!(
        recorder.series.lock().expect("series").contains(dropped),
        "the expired payload is dropped as unavailable"
    );
    // Release the blocking reader still parked on the FIFO.
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo)
            .expect("the FIFO opens"),
    );
}

/// Proves capture follows the policy admitted with each call: disabling
/// capture while a `Metadata` call is in flight records that call under the
/// `Metadata` version, and only calls admitted afterwards record the
/// `Disabled` version, each still as a metadata row.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_capture_policy_change_affects_only_later_admissions() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        replica(&fixture, dispatch.clone()).await,
    );
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let gateway = GatewayAdministration::new(&state);
    let write = |mode| GatewayCapturePolicyWrite {
        mode,
        payload_fields: BTreeSet::new(),
    };
    gateway
        .put_capture(&admin(tenant), write(GatewayCaptureMode::Metadata))
        .await
        .expect("metadata policy stores");
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(10));

    dispatch.push(Step::Park(completed(100, 50)));
    let in_flight = tokio::spawn({
        let state = state.clone();
        let caller = caller.clone();
        let request = call();
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, request)
                .await
        }
    });
    dispatch.entered().await;
    gateway
        .put_capture(&admin(tenant), write(GatewayCaptureMode::Disabled))
        .await
        .expect("disabled policy stores");
    dispatch.release(1);
    let first = in_flight
        .await
        .expect("call task joins")
        .expect("the call admitted under Metadata completes");

    dispatch.push(Step::Return(completed(100, 50)));
    let second = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("the call admitted under Disabled completes");
    drain_gateway(&state).await;
    assert_eq!(
        scribe.rows(),
        4,
        "both admissions deliver their call row and attempt span"
    );
    let version = |call_id| self::captured(&scribe, call_id)["capture_policy_version"].clone();
    let (metadata, disabled) = (version(first.call_id), version(second.call_id));
    assert_ne!(
        metadata, disabled,
        "each row records the policy admitted with its call"
    );
    assert!(
        metadata.as_u64().expect("a version") < disabled.as_u64().expect("a version"),
        "the in-flight call keeps the earlier Metadata version"
    );
}
