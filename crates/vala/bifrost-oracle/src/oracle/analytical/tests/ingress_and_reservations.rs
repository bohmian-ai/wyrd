/// A coordinator request body that never resolves on its own.
///
/// Stands in for a coordinator that keeps its channel open after the graph
/// it addressed has settled, so only the graph itself can end the body.
struct OpenCoordinatorBody;

impl http_body::Body for OpenCoordinatorBody {
    /// Matches the coordinator channel's chunk type.
    type Data = bytes::Bytes;
    /// The open body never fails.
    type Error = std::convert::Infallible;

    /// Stays pending forever, as an idle coordinator channel does.
    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::task::Poll::Pending
    }
}

/// A settled graph ends the coordinator body that still holds it.
///
/// Upstream keeps a stage's task data, and every reservation inside it,
/// until the coordinator channel's request body ends. A graph that settles
/// while its coordinator keeps the channel open must therefore end that
/// body itself, or those reservations outlive the graph with no owner.
///
/// Required mutation RED: drop the settlement check from
/// [`ReplayBody::poll_frame`] and the body stays pending after settlement.
///
/// # Panics
///
/// Panics when the body ends before settlement or stays open after it.
#[tokio::test]
async fn settled_graph_ends_its_open_coordinator_body() {
    use http_body::Body as _;

    let now = Utc::now();
    let fixture = GraphFixture::new(now);
    let plan = fixture.leader_message(StageOperationV1::SetPlan);
    fixture
        .send(&plan, now)
        .await
        .expect("the reserving leader activates the graph");
    let lease = fixture
        .ingress
        .retain_connection(fixture.graph)
        .expect("a live graph retains a coordinator connection");
    let mut body = std::pin::pin!(
        super::super::analytical_transport::ReplayBody::new(
            std::collections::VecDeque::new(),
            OpenCoordinatorBody,
        )
        .with_lease(lease)
    );
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(body.as_mut().poll_frame(cx)))
            .await
            .is_pending(),
        "a live graph leaves its coordinator body open"
    );

    fixture
        .ingress
        .shutdown()
        .await
        .expect("the follower settles its graph without a poisoned lock");
    assert!(
        matches!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(body.as_mut().poll_frame(cx))).await,
            std::task::Poll::Ready(None)
        ),
        "the settled graph ends the body its coordinator still holds open"
    );
}

/// A graph is released only after every holder of it has ended.
///
/// Coordinator connections and attempts are separate holders of the same
/// graph, and a graph may be released only when both are gone.
///
/// # Panics
///
/// Panics when a graph is released beneath a live holder, when a settled
/// graph is retained, or when a failed cleanup is reported as clean.
#[tokio::test]
async fn follower_graph_release_waits_for_every_holder() {
    let now = Utc::now();
    let mut fixture = GraphFixture::new(now);
    let plan = fixture.leader_message(StageOperationV1::SetPlan);
    let attempt = fixture
        .send(&plan, now)
        .await
        .expect("the reserving leader activates the graph");
    let first = fixture
        .ingress
        .retain_connection(fixture.graph)
        .expect("a live graph retains a coordinator connection");
    let second = fixture
        .ingress
        .retain_connection(fixture.graph)
        .expect("nested calls for one graph share its ownership");

    // The attempt ends, but two coordinator connections still address the
    // graph, so nothing may be released yet.
    fixture
        .ingress
        .finish_attempt(attempt, AnalyticalAttemptOutcome::Success)
        .expect("the graph's only attempt settles");
    assert!(
        fixture.ingress.published(fixture.graph).is_ok(),
        "an open coordinator connection keeps the graph addressable"
    );
    drop(first);
    assert!(
        fixture.ingress.published(fixture.graph).is_ok(),
        "the graph is retained while its last connection is still open"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("graphs are readable"),
        1,
        "no supervisor guard was released beneath a live connection"
    );

    // The last connection closes. Its drop is synchronous and hands the
    // graph to the ingress's own driver, which shutdown joins.
    drop(second);
    let settled = fixture
        .ingress
        .shutdown()
        .await
        .expect("the follower shuts down without a poisoned lock");
    assert_eq!(
        settled.graphs_retained, 0,
        "a fully drained graph was released, not retained"
    );
    assert!(
        fixture
            .ingress
            .live()
            .expect("ownership is readable")
            .is_clean(),
        "the follower retains nothing after its last connection closed"
    );
    assert_eq!(
        fixture.reservations.held_grants(),
        1,
        "settlement leaves the grant to its leader's stream"
    );
    drop(fixture.grant.take());
    assert_eq!(
        fixture.reservations.held_grants(),
        0,
        "closing the leader's stream ends the grant"
    );

    follower_retains_a_graph_it_cannot_release().await;
    follower_scopes_one_upstream_worker_to_each_graph().await;
}

/// Proves each graph owns its own upstream worker for exactly its lifetime.
///
/// Upstream caches a stage's decoded task data on the worker that served
/// it, and those cached plans own the exchange connections that charge the
/// graph's envelope. A worker shared across graphs would therefore hold one
/// graph's envelope charged for another graph's cache, and settlement could
/// never join it. This pins the three properties settlement depends on: a
/// live graph resolves a worker, two graphs never resolve the same one, and
/// a settled graph resolves none at all.
///
/// # Panics
///
/// Panics when a live graph resolves no worker, two graphs share one, or a
/// settled graph still resolves one.
async fn follower_scopes_one_upstream_worker_to_each_graph() {
    let now = Utc::now();
    let fixture = GraphFixture::new(now);
    let attempt = fixture
        .send(&fixture.leader_message(StageOperationV1::SetPlan), now)
        .await
        .expect("the reserving leader activates the graph");
    let live = fixture
        .ingress
        .graph_worker(&fixture.graph)
        .expect("ownership is readable")
        .expect("a live graph owns an upstream worker");

    // A second graph on the same follower must not share the first graph's
    // task cache, or settling either would wait on the other's plans.
    let sibling = GraphFixture::new(now);
    let sibling_attempt = sibling
        .send(&sibling.leader_message(StageOperationV1::SetPlan), now)
        .await
        .expect("the reserving leader activates the sibling graph");
    let other = sibling
        .ingress
        .graph_worker(&sibling.graph)
        .expect("ownership is readable")
        .expect("a live sibling graph owns an upstream worker");
    drop(live);
    drop(other);

    // Settlement takes the graph's own worker, so nothing may enter its
    // cache afterwards and the cache itself is gone.
    fixture
        .ingress
        .finish_attempt(attempt, AnalyticalAttemptOutcome::Success)
        .expect("the graph's only attempt settles");
    assert!(
        fixture
            .ingress
            .graph_worker(&fixture.graph)
            .expect("ownership is readable")
            .is_none(),
        "a settled graph still resolved an upstream worker"
    );
    // The sibling is untouched by that settlement, which is the observable
    // consequence of the two graphs never having shared one worker.
    assert!(
        sibling
            .ingress
            .graph_worker(&sibling.graph)
            .expect("ownership is readable")
            .is_some(),
        "settling one graph took another graph's upstream worker"
    );
    sibling
        .ingress
        .finish_attempt(sibling_attempt, AnalyticalAttemptOutcome::Success)
        .expect("the sibling graph's only attempt settles");
}

/// An `ExecuteTask`-first graph settles no later than its signed deadline.
///
/// Upstream sends its plan on a spawned coordinator-channel task, so a
/// valid `ExecuteTask` may activate a graph before any `SetPlan` arrives.
/// The end of that unary request is *not* a departure signal — upstream may
/// keep producing rows after consuming the request body — so the graph
/// stays owned. Its bound is therefore the one the leader already signed:
/// the absolute deadline in the retained binding. The single ingress-owned
/// driver observes it, moves the graph to draining, cancels it, and runs
/// the same settlement every other terminal path runs. A sibling graph whose
/// last connection closed settles inline at once, while its grant stays held
/// until its leader's stream closes.
///
/// # Panics
///
/// Panics when a live `ExecuteTask`-first graph is released by the end of
/// its unary request, when it outlives its signed deadline, when a grant
/// outlives or precedes its leader's stream, or when the bounded settlement queue
/// cannot hold one wake plus one settlement per admitted graph.
#[tokio::test]
async fn execute_task_first_without_set_plan_settles_at_signed_deadline() {
    let now = Utc::now();
    let target_deadline = now + chrono::Duration::milliseconds(400);
    let fixture = GraphFixture::with_deadline(now, target_deadline);

    // One wake and one terminal settlement per admitted graph must fit, or
    // a valid settlement would be retained as a queue-full cleanup failure.
    assert_eq!(
        fixture.ingress.settlement_capacity(),
        2 * fixture.reservations.max_concurrent_graphs(),
        "the settlement queue must hold one wake plus one settlement per admitted graph"
    );

    // The sibling activates first, with a deadline far past the target's;
    // dropping its only connection settles it inline.
    let (sibling_graph, mut sibling_message, sibling_grant) =
        fixture.sibling(now, now + chrono::Duration::seconds(60));
    sibling_message.operation = StageOperationV1::SetPlan;
    sibling_message.task_id = None;
    fixture
        .send(&sibling_message, now)
        .await
        .expect("the reserving leader activates the sibling graph");
    drop(
        fixture
            .ingress
            .retain_connection(sibling_graph)
            .expect("a live graph retains a coordinator connection"),
    );

    // The target activates from `ExecuteTask` alone. No coordinator channel
    // is ever opened for it, and its unary request has already returned.
    fixture
        .send(&fixture.leader_message(StageOperationV1::ExecuteTask), now)
        .await
        .expect("the reserving leader activates the graph from ExecuteTask alone");
    assert!(
        fixture
            .ingress
            .graph_worker(&fixture.graph)
            .expect("graph ownership is readable")
            .is_some(),
        "a completed unary ExecuteTask must not release valid work"
    );

    // Past the signed deadline the target settles and releases everything.
    tokio::time::timeout(Duration::from_secs(3), async {
        while fixture.ingress.published(fixture.graph).is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the target graph settles at its signed deadline");
    assert!(
        fixture
            .ingress
            .graph_worker(&fixture.graph)
            .expect("graph ownership is readable")
            .is_none(),
        "a settled graph released its upstream worker"
    );
    assert!(
        fixture.supervisor.graph_runtime(fixture.graph).is_err(),
        "a settled graph released its supervisor registration and query runtime"
    );
    // Shutdown joins the one settlement driver rather than a detached
    // cleanup task.
    let inspection = tokio::time::timeout(Duration::from_secs(10), fixture.ingress.shutdown())
        .await
        .expect("the one settlement driver joins within the bound")
        .expect("the follower shuts down without a poisoned lock");
    assert_eq!(
        inspection.graphs_retained, 0,
        "both graphs were released, not retained"
    );
    assert!(
        fixture
            .ingress
            .live()
            .expect("ownership is readable")
            .is_clean(),
        "the follower retains nothing after both graphs settled"
    );
    // The sibling's grant is its leader's open stream: held through the
    // whole settlement above, and ended only by that stream closing.
    assert_eq!(fixture.reservations.held_grants(), 2);
    drop(sibling_grant);
    assert_eq!(
        fixture.reservations.held_grants(),
        1,
        "closing the sibling's stream ends only its own grant"
    );
}

/// A retained follower cleanup failure alone fails production readiness.
///
/// The node's Analytical handle is what production readiness consults, and
/// a live graph is not a reason to stop serving: a healthy active graph and
/// its live attempt leave the handle healthy. A graph the follower could
/// *not* settle is different — it is a leak this node still owns and can
/// name — so the same handle reports unhealthy, which is the exact
/// predicate `Oracle::is_ready` adds to its startup and admission checks.
///
/// # Panics
///
/// Panics when an active graph fails readiness, when a retained cleanup
/// failure is not counted, or when it leaves the handle healthy.
#[tokio::test]
async fn analytical_cleanup_failure_fails_production_readiness() {
    let now = Utc::now();
    let fixture = GraphFixture::new(now);
    let handle = fixture.execution_handle();
    assert!(
        handle.is_healthy(),
        "a node owning no graph at all is healthy"
    );

    let attempt = fixture
        .send(&fixture.leader_message(StageOperationV1::SetPlan), now)
        .await
        .expect("the reserving leader activates the graph");
    assert!(
        handle.is_healthy(),
        "a live, healthy graph does not make the node unready"
    );

    // A stage the follower's settlement never joins, so the supervisor
    // refuses to release the graph for a reason the follower owns.
    let stray = fixture
        .supervisor
        .spawn_attempt(stray_attempt_key(fixture.graph))
        .expect("an active graph admits one more stage");
    fixture
        .ingress
        .finish_attempt(attempt, AnalyticalAttemptOutcome::Success)
        .expect_err("a graph with a live stray attempt cannot be settled");

    let retained = fixture.ingress.live().expect("ownership is readable");
    assert_eq!(
        retained.cleanup_failures, 1,
        "the follower named exactly one graph it could not release"
    );
    assert!(
        fixture.supervisor.is_healthy(),
        "the supervisor itself is still serviceable, so readiness must fail for the retained failure alone"
    );
    assert!(
        !handle.is_healthy(),
        "a retained follower cleanup failure fails production readiness"
    );
    drop(stray);
}

/// Proves a graph a settlement cannot release is retained until shutdown.
///
/// Split from the release test only to keep each phase readable; it is the
/// second half of the same scenario. A live stray attempt is the only owner
/// that can block a release, so shutdown, which cancels every attempt
/// before it sweeps graphs, is what finally returns the envelope.
///
/// # Panics
///
/// Panics when a failed cleanup releases a graph or is reported as clean,
/// when a lease resolved before settlement admits an attempt after it, or
/// when shutdown leaves the graph retained once its stray is cancelled.
async fn follower_retains_a_graph_it_cannot_release() {
    // A graph with a stage its settlement never joins cannot be released.
    // The follower must report that as a failure and keep everything it
    // owns.
    let now = Utc::now();
    let fixture = GraphFixture::new(now);
    let attempt = fixture
        .send(&fixture.leader_message(StageOperationV1::SetPlan), now)
        .await
        .expect("the reserving leader activates the graph");
    let stray = fixture
        .supervisor
        .spawn_attempt(stray_attempt_key(fixture.graph))
        .expect("an active graph admits one more stage");
    // A request that resolved the lease before settlement began, as an
    // in-flight SetPlan does, still holds it once the graph is draining.
    let in_flight = fixture
        .ingress
        .published(fixture.graph)
        .expect("the live graph is published");
    fixture
        .ingress
        .finish_attempt(attempt, AnalyticalAttemptOutcome::Success)
        .expect_err("a graph with a live stray attempt cannot be settled");
    assert!(
        matches!(
            in_flight.admit_attempt(stray_attempt_key(fixture.graph)),
            Err(BifrostError::QueryExecutionFailed)
        ),
        "a lease whose graph began settling admits no attempt"
    );
    assert_eq!(
        in_flight.live_attempts().expect("attempts are readable"),
        0,
        "the refused admission left no attempt behind"
    );
    drop(in_flight);
    let retained = fixture.ingress.live().expect("ownership is readable");
    assert_eq!(retained.graphs, 1, "the unreleased graph is still owned");
    assert_eq!(
        retained.cleanup_failures, 1,
        "the follower recorded exactly why the graph could not be released"
    );
    assert!(
        !retained.is_clean(),
        "a retained cleanup failure fails follower readiness"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("graphs are readable"),
        1,
        "a failed settlement released no supervisor guard"
    );

    // Shutdown closes admission first, then reports what stayed retained.
    let refused = fixture
        .send(&fixture.leader_message(StageOperationV1::ExecuteTask), now)
        .await;
    let inspection = fixture
        .ingress
        .shutdown()
        .await
        .expect("the follower shuts down without a poisoned lock");
    assert!(
        matches!(refused, Err(BifrostError::QueryExecutionFailed)),
        "a draining graph admits nothing new"
    );
    assert_eq!(
        (inspection.attempts_settled, inspection.graphs_retained),
        (1, 0),
        "shutdown cancels the stray attempt, and with nothing left holding the graph it returns the envelope"
    );
    drop(stray);
    assert!(
        matches!(
            fixture
                .send(&fixture.leader_message(StageOperationV1::SetPlan), now)
                .await,
            Err(BifrostError::QueryAdmissionRejected)
        ),
        "a shut-down follower admits no further stage work"
    );
}

/// A failed activation publishes nothing and hands the reservation back.
///
/// Activation is a transaction across two fallible steps — the retained
/// binding and the supervisor registration — and a failure in either must
/// leave the follower exactly as it was: no published graph, no charged
/// envelope, and the held grant restored with its envelope so a serialized
/// waiter can still activate it. A registration refused because the graph
/// is taken drives it.
///
/// # Panics
///
/// Panics when a failed activation publishes a graph, consumes the
/// reservation before its expiry, or resurrects it after.
#[tokio::test]
async fn graph_activation_failure_rolls_back_without_publication() {
    // A supervisor registration that is refused because the graph is taken.
    let now = Utc::now();
    let fixture = GraphFixture::new(now);
    let occupying = fixture_oracle_role()
        .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Analytical, 8))
        .expect("an idle Oracle admits one analytical query");
    let occupying_runtime = occupying.execution().clone();
    let occupied = fixture
        .supervisor
        .register_graph(fixture.graph, occupying, occupying_runtime)
        .expect("the fixture supervisor accepts one direct registration");
    assert!(
        fixture
            .send(&fixture.leader_message(StageOperationV1::SetPlan), now)
            .await
            .is_err(),
        "a graph the supervisor refuses is not activated"
    );
    assert!(
        fixture.ingress.published(fixture.graph).is_err(),
        "a refused registration published no graph"
    );
    assert_eq!(
        fixture.reservations.graph_leases_activated_total(),
        0,
        "a refused registration charged no envelope"
    );
    occupied
        .release()
        .expect("the direct registration releases cleanly");
    fixture
        .send(&fixture.leader_message(StageOperationV1::SetPlan), now)
        .await
        .expect("a serialized waiter activates the restored reservation");
    assert_eq!(
        fixture.reservations.graph_leases_activated_total(),
        1,
        "the restored reservation became exactly one graph"
    );
}

/// A graph activates exactly once, whichever authorized message arrives first.
///
/// Upstream sends its plan on a spawned coordinator-channel task, so
/// `SetPlan` and `ExecuteTask` legitimately arrive in either order, and two
/// equivalent messages can race. All three must converge on one activation:
/// one envelope charge, one supervisor registration, and the identical
/// owner handed to every caller. A message that names the same graph under a
/// different reservation is refused immediately rather than activating a
/// competing one.
///
/// # Panics
///
/// Panics when a graph is activated more than once, when two callers receive
/// different owners, or when a mismatched reservation is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graph_lease_activation_is_order_independent_and_shared() {
    for (first, second) in [
        (StageOperationV1::SetPlan, StageOperationV1::ExecuteTask),
        (StageOperationV1::ExecuteTask, StageOperationV1::SetPlan),
    ] {
        let now = Utc::now();
        let fixture = GraphFixture::new(now);
        fixture
            .send(&fixture.leader_message(first), now)
            .await
            .expect("the first authorized message activates the graph");
        let activated = fixture
            .ingress
            .published(fixture.graph)
            .expect("activation published exactly one owner");
        fixture
            .send(&fixture.leader_message(second), now)
            .await
            .expect("the second authorized message reuses the same graph");
        assert!(
            Arc::ptr_eq(
                &activated,
                &fixture
                    .ingress
                    .published(fixture.graph)
                    .expect("the graph is still published")
            ),
            "both orderings share the identical graph owner"
        );
        assert_eq!(
            fixture.reservations.graph_leases_activated_total(),
            1,
            "the follower charged the reserved envelope exactly once"
        );
        assert_eq!(
            fixture
                .supervisor
                .live_graphs()
                .expect("graphs are readable"),
            1,
            "the graph registered with the node supervisor exactly once"
        );
    }

    // Two equivalent messages released together from separate tasks. The
    // barrier is the synchronization point, so the race is deterministic
    // rather than timing-dependent.
    let now = Utc::now();
    let fixture = Arc::new(GraphFixture::new(now));
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let racers = (1u8..=2)
        .map(|_| {
            let fixture = Arc::clone(&fixture);
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                let message = fixture.leader_message(StageOperationV1::SetPlan);
                gate.wait().await;
                fixture.send(&message, now).await.map(|_| ())
            })
        })
        .collect::<Vec<_>>();
    for racer in racers {
        racer
            .await
            .expect("a racing sender must not panic")
            .expect("a concurrent duplicate reuses the activated graph");
    }
    assert_eq!(
        fixture.reservations.graph_leases_activated_total(),
        1,
        "a concurrent duplicate did not charge a second envelope"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("graphs are readable"),
        1,
        "a concurrent duplicate did not register a second graph"
    );

    // A different reservation for the same graph is not a duplicate; it is a
    // competing owner, and it is refused before anything is decoded.
    let mut mismatched = fixture.leader_message(StageOperationV1::ExecuteTask);
    mismatched.reservation_id = Uuid::from_u128(77).to_string();
    assert!(
        matches!(
            fixture.send(&mismatched, now).await,
            Err(BifrostError::QueryPeerSecurity)
        ),
        "a message naming a different reservation for a live graph is refused"
    );
    assert_eq!(
        fixture.reservations.graph_leases_activated_total(),
        1,
        "the refusal did not activate a competing graph"
    );
}

/// A live graph lease retains its exact reservation and first-ticket authority.
///
/// The retained binding is the union of the reservation half — identity,
/// reserving leader and fence, original expiry, and envelope — and the
/// immutable graph half of the first verified stage ticket. Every later
/// message is authorized against it before anything is decoded, resolved, or
/// read, and neither half may be widened or replaced by a later message.
///
/// # Panics
///
/// Panics when a mutated message is admitted, when a legitimate coordinator
/// is refused, or when a refusal reaches a provider.
#[tokio::test]
async fn graph_lease_binding_mutation_is_refused_before_io() {
    let now = Utc::now();
    let fixture = GraphFixture::new(now);

    // The reserving leader activates the graph even though the destination
    // cut deliberately does not name it.
    let activate = fixture.leader_message(StageOperationV1::SetPlan);
    fixture
        .send(&activate, now)
        .await
        .expect("the reserving leader activates the graph it reserved");
    assert_eq!(
        fixture.reservations.graph_leases_activated_total(),
        1,
        "one reservation became exactly one graph"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("graphs are readable"),
        1,
        "activation registered the graph with the node supervisor"
    );

    // A middle-stage participant named by the immutable cut is a valid
    // later coordinator for the same graph.
    let mut participant = fixture.leader_message(StageOperationV1::ExecuteTask);
    participant.source_node_id = NodeId::new(Uuid::from_u128(4));
    participant.source_fence = 9;
    fixture
        .send(&participant, now)
        .await
        .expect("a coordinator named by the immutable cut addresses the live graph");

    // A source in neither authorization branch is refused, and neither
    // branch widens the other.
    let mut stranger = fixture.leader_message(StageOperationV1::ExecuteTask);
    stranger.source_node_id = NodeId::new(Uuid::from_u128(99));
    stranger.source_fence = 1;
    assert!(
        fixture.send(&stranger, now).await.is_err(),
        "a coordinator that is neither the reserving leader nor an exact cut \
         participant is refused"
    );
    let mut restarted = fixture.leader_message(StageOperationV1::ExecuteTask);
    restarted.source_node_id = NodeId::new(Uuid::from_u128(4));
    restarted.source_fence = 10;
    assert!(
        fixture.send(&restarted, now).await.is_err(),
        "a cut participant presenting a different fence is a different \
         incarnation and is refused"
    );
    let mut restarted_leader = fixture.leader_message(StageOperationV1::ExecuteTask);
    restarted_leader.source_fence = 4;
    assert!(
        fixture.send(&restarted_leader, now).await.is_err(),
        "the reserving leader's authority is its exact node and fence pair"
    );

    // Every immutable field of the first ticket is retained, and mutating
    // any one of them refuses the message.
    let mut widened_deadline = fixture.leader_message(StageOperationV1::ExecuteTask);
    widened_deadline.absolute_deadline_ms += 60_000;
    assert!(
        fixture.send(&widened_deadline, now).await.is_err(),
        "a later message may not extend the graph's absolute deadline"
    );
    let mut widened_cut = fixture.leader_message(StageOperationV1::ExecuteTask);
    widened_cut
        .participants
        .push(super::super::peer::StageParticipantV1 {
            node_id: Uuid::from_u128(5).as_bytes().to_vec(),
            fence: 1,
            address: "https://intruder.invalid/".to_owned(),
            reservation_id: Uuid::from_u128(55).to_string(),
        });
    assert!(
        fixture.send(&widened_cut, now).await.is_err(),
        "a later message may not widen the immutable participant cut"
    );

    assert_eq!(
        fixture.reservations.graph_leases_activated_total(),
        1,
        "no refused message activated a second envelope"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("graphs are readable"),
        1,
        "the live graph survived every refusal unchanged"
    );
}

/// Builds the production admission owner with exactly one Analytical query.
///
/// One query's worth of Analytical capacity is what makes a second
/// Analytical caller queue rather than proceed, which is the only honest
/// way to observe that a retained graph is still holding this node's
/// capacity.
fn single_slot_analytical_admission() -> Arc<super::super::admission::OracleAdmission> {
    super::super::admission::admission_owner_for_test(
        super::super::admission::OracleAdmissionConfig {
            analytical_slots: 1,
            max_queue_wait: Duration::from_secs(30),
            ..super::super::admission::OracleAdmissionConfig::default()
        },
        super::super::admission::tests::test_resources(),
    )
}

/// Leases one leader graph from a real admission owner, production-shaped.
///
/// The returned guard owns the Analytical attempt exactly as a live query
/// stream's does, which is what lets the terminal path drive the real
/// admission transfer rather than a test-held substitute.
///
/// # Panics
///
/// Panics when the owner cannot admit or the handle cannot lease, which
/// would make every ownership assertion built on the result vacuous.
async fn lease_over_production_admission(
    fixture: &GraphFixture,
    handle: &AnalyticalExecutionHandle,
    admission: &Arc<super::super::admission::OracleAdmission>,
    now: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> (
    Box<super::super::admission::AdmittedQueryGuard>,
    AnalyticalGraphKey,
) {
    let mut admitted = admission
        .admit(super::super::admission::PreparedAdmission {
            tenant: fixture.tenant_id,
            query_class: QueryClass::Analytical,
            target_partitions: 8,
            deadline: std::time::Instant::now() + Duration::from_mins(1),
            cancellation: CancellationToken::new(),
        })
        .await
        .expect("an idle Oracle admits one analytical query");
    let attempt = fixture_attempt(301, 302);
    let cut = super::super::participant_cut::tests::analytical_cut(
        now,
        fixture.node_id.as_uuid().as_u128(),
        expires_at,
    );
    let (session, ownership) = handle
        .lease_session(super::AnalyticalLeaseInputs {
            attempt: &attempt,
            cut: &cut,
            context: &context_for_leasing(),
            admitted: &mut admitted,
            config: min_grant_lease_config(),
            deadline: tokio::time::Instant::now() + Duration::from_mins(1),
        })
        .expect("the leader leases one session from its admitted envelope");
    drop(session);
    let graph = ownership.key().graph();
    // Production shape: the stream owns the guard and the guard owns the
    // Analytical attempt, so settlement drives the real transfer.
    admitted.analytical = Some(ownership);
    (Box::new(admitted), graph)
}

/// A failed cleanup keeps this query's admission charged with its graph.
///
/// Admission has to follow ownership, not the stream that started it. The
/// production terminal moves the permit into the graph *before* it runs
/// settlement, so a cleanup that cannot be confirmed leaves the envelope and
/// the permit charged together: the class stays occupied, `active_queries`
/// stays at one, and a queued Analytical caller keeps waiting for capacity
/// this node has not actually returned. Releasing the permit at the terminal
/// instead would hand that waiter a slot backed by a stranded envelope, and
/// false readiness would not retract a grant already made.
///
/// # Panics
///
/// Panics when a failed settlement returns admission early, when a queued
/// waiter is admitted against retained capacity, or when authoritative
/// cleanup fails to return both owners in order.
/// Asserts that an unconfirmed analytical settlement left `graph` draining,
/// retained its admission permit, and marked `handle` unhealthy.
///
/// # Panics
///
/// Panics if any draining, readiness, or admission invariant fails.
fn assert_unconfirmed_settlement_retains_admission(
    fixture: &GraphFixture,
    handle: &AnalyticalExecutionHandle,
    admission: &super::super::admission::OracleAdmission,
    graph: AnalyticalGraphKey,
) {
    assert!(
        fixture.supervisor.retains_admission_for_test(graph),
        "the retained graph holds the permit the stream handed over"
    );
    assert_eq!(
        admission.runtime_inspection().active_queries,
        1,
        "a failed settlement leaves the query's admission charged"
    );
    assert_eq!(
        fixture
            .supervisor
            .draining_graphs()
            .expect("the supervisor reports retained cleanup"),
        1,
        "the graph is retained as draining rather than removed"
    );
    assert!(
        !handle.is_healthy(),
        "a node retaining an unsettled graph does not advertise readiness"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_graph_cleanup_keeps_its_query_admission_charged() {
    let now = Utc::now();
    let expires_at = now + chrono::Duration::seconds(60);
    let fixture = GraphFixture::new(now);
    let handle = fixture.execution_handle();
    let admission = single_slot_analytical_admission();
    let (admitted, graph) =
        lease_over_production_admission(&fixture, &handle, &admission, now, expires_at).await;
    let admitted = *admitted;

    // The injected cleanup failure: a stage of this graph the settlement
    // sequence never joins, so the graph cannot be confirmed released.
    let stray = fixture
        .supervisor
        .spawn_attempt(stray_attempt_key(graph))
        .expect("an active graph admits one more stage");

    let queued_admission = Arc::clone(&admission);
    let queued_tenant = fixture.tenant_id;
    let queued = tokio::spawn(async move {
        queued_admission
            .admit(super::super::admission::PreparedAdmission {
                tenant: queued_tenant,
                query_class: QueryClass::Analytical,
                target_partitions: 8,
                deadline: std::time::Instant::now() + Duration::from_secs(30),
                cancellation: CancellationToken::new(),
            })
            .await
    });
    settle_lifecycle().await;
    assert!(
        !queued.is_finished(),
        "the second Analytical caller queues behind the charged class slot"
    );

    let mut stream_admission = Some(admitted);
    let settlement = super::super::query_stream::settle_analytical(
        &mut stream_admission,
        wyrd_spec::vala::api::QueryTerminalOutcome::Failed,
    )
    .await;
    assert!(
        !settlement.clean,
        "an unconfirmed cleanup cannot report a clean settlement"
    );
    assert!(
        settlement.transferred,
        "the graph took this query's admission owner before settlement"
    );
    assert!(
        stream_admission.is_none(),
        "a transferred permit is no longer the stream's to release"
    );
    assert_unconfirmed_settlement_retains_admission(&fixture, &handle, &admission, graph);
    settle_lifecycle().await;
    assert!(
        !queued.is_finished(),
        "false readiness does not retract capacity, so the waiter stays queued"
    );

    // Cleanup becomes authoritative: the stage that blocked it is gone, and
    // removing the graph returns its envelope first and its permit second.
    drop(stray);
    fixture
        .supervisor
        .release_graph(graph)
        .expect("an idle graph releases once its last stage is gone");
    let queued = queued
        .await
        .expect("the queued admission task completes")
        .expect("the queued caller is admitted once the graph returns its owners");
    assert_eq!(
        admission.runtime_inspection().active_queries,
        1,
        "the returned capacity is now charged to the caller that waited for it"
    );
    queued.release();
    assert_eq!(
        admission.runtime_inspection().active_queries,
        0,
        "every admission this query held returns exactly once"
    );
}

/// Every peer call this graph makes ends by the envelope's own deadline.
///
/// A permanently pending peer is the only failure a reservation owner
/// cannot distinguish from a slow one, and awaiting it directly would park
/// reservation, cleanup, settlement, and shutdown behind one unreachable
/// node. Graph cancellation interrupts an in-flight admission, the graph
/// deadline interrupts one nothing cancels, and no peer call begins after
/// the deadline. Once admitted, a terminal drops every grant at once: there
/// is no release RPC to bound and no residue to retain.
///
/// # Panics
///
/// Panics when a peer call outlives its bound, or when a terminal leaves a
/// grant held or the graph retained.
#[tokio::test(start_paused = true)]
async fn graph_peer_operations_are_bounded_by_the_graph_deadline() {
    Box::pin(assert_cancellation_interrupts_a_pending_reservation()).await;
    Box::pin(assert_the_deadline_interrupts_a_pending_reservation()).await;
    Box::pin(assert_terminal_drops_every_grant()).await;
}

/// Graph cancellation ends a reservation no participant will ever answer.
///
/// # Panics
///
/// Panics when a cancelled graph still addresses a further participant or
/// never publishes its reservation verdict.
async fn assert_cancellation_interrupts_a_pending_reservation() {
    let expires_at = Utc::now() + chrono::Duration::seconds(60);
    let mut fixture = ReservationFixture::start_bounded(
        2,
        expires_at,
        tokio::time::Instant::now() + Duration::from_mins(10),
    );
    fixture.transport.hang_reserves();
    let participants = fixture.lifecycle.participants();
    let publish = fixture.lifecycle.publish_participants();
    tokio::pin!(publish);
    assert!(
        futures_util::poll!(publish.as_mut()).is_pending(),
        "reservation parks on the first unanswerable participant"
    );
    assert_eq!(
        fixture.transport.reserves().len(),
        1,
        "reservation parks on the first unanswerable participant"
    );
    fixture
        .graph
        .supervisor
        .graph_cancellation(fixture.graph.graph)
        .expect("the registered graph owns a cancellation child")
        .expect("the registered graph owns a cancellation child")
        .cancel();
    let cancelled_at = tokio::time::Instant::now();
    let refused = publish
        .await
        .expect_err("a cancelled reservation cannot publish a cut");
    assert!(
        matches!(refused, BifrostError::QueryAdmissionRejected),
        "an interrupted reservation takes the existing refusal path: {refused:?}"
    );
    assert!(
        tokio::time::Instant::now() < cancelled_at + Duration::from_secs(1),
        "cancellation ends the reservation immediately, not at the far deadline"
    );
    assert_eq!(
        fixture.transport.reserves().len(),
        1,
        "cancellation stops reservation instead of charging the next participant"
    );
    assert!(
        participants.get().is_none(),
        "no partial cut is ever published"
    );
}

/// The graph deadline ends a reservation nothing else interrupts.
///
/// # Panics
///
/// Panics when an unanswerable participant parks reservation past the
/// envelope's own bound.
async fn assert_the_deadline_interrupts_a_pending_reservation() {
    let expires_at = Utc::now() + chrono::Duration::seconds(60);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut fixture = ReservationFixture::start_bounded(2, expires_at, deadline);
    fixture.transport.hang_reserves();
    let refused = fixture
        .lifecycle
        .publish_participants()
        .await
        .expect_err("a reservation nothing answers cannot publish a cut");
    assert!(
        matches!(refused, BifrostError::QueryAdmissionRejected),
        "a timed-out reservation takes the existing refusal path: {refused:?}"
    );
    let ended = tokio::time::Instant::now();
    assert!(
        ended >= deadline && ended < deadline + Duration::from_secs(1),
        "the reservation ended at the graph's own deadline, not at some other bound"
    );
    assert!(
        fixture
            .transport
            .call_instants()
            .iter()
            .all(|began| *began < deadline),
        "no peer call begins after the graph deadline"
    );
}

/// A terminal drops every participant grant and settles with no residue.
///
/// # Panics
///
/// Panics when a grant survives settlement, when settlement issues a peer
/// call, or when the graph stays retained.
async fn assert_terminal_drops_every_grant() {
    let expires_at = Utc::now() + chrono::Duration::seconds(60);
    let mut fixture = ReservationFixture::start_bounded(
        2,
        expires_at,
        tokio::time::Instant::now() + Duration::from_secs(5),
    );
    fixture
        .lifecycle
        .publish_participants()
        .await
        .expect("every addressed follower accepted its grant");
    assert!(
        fixture.transport.releases().is_empty(),
        "a published cut keeps every grant held"
    );
    let calls = fixture.transport.call_instants().len();
    fixture
        .lifecycle
        .settle(AnalyticalAttemptOutcome::Failed)
        .await
        .expect("dropping the grants leaves nothing to retain");
    let mut released = fixture.transport.releases();
    released.sort_by_key(|(node, _)| node.as_uuid());
    assert_eq!(
        released,
        vec![
            (
                fixture.remote[0].1.node_id,
                Uuid::from_u128(200).to_string()
            ),
            (
                fixture.remote[1].1.node_id,
                Uuid::from_u128(201).to_string()
            ),
        ],
        "settlement closes every grant stream exactly once"
    );
    assert_eq!(
        fixture.transport.call_instants().len(),
        calls,
        "closing a grant is a stream drop, not another peer call"
    );
    assert_eq!(fixture.draining(), 0, "nothing remote is left to retain");
    assert_eq!(
        fixture
            .graph
            .supervisor
            .live_graphs()
            .expect("the supervisor reports live graphs"),
        0,
        "the graph and its admission are returned at settlement"
    );
}

/// Deterministic peer transport recording every grant it opens and closes.
///
/// Every outcome is chosen by the test rather than by timing, which is what
/// makes partial admission and refusal observable without a sleep or a
/// live peer.
struct ReservingTransport {
    /// Participants a grant was requested from, in issue order.
    reserved: std::sync::Mutex<Vec<NodeId>>,
    /// Grants whose stream the leader closed, with the grant named.
    released: Arc<std::sync::Mutex<Vec<(NodeId, String)>>>,
    /// The monotonic instant every peer call began at.
    ///
    /// A bound is only provable against the clock the bound is expressed
    /// in, so the call sites are stamped rather than merely counted.
    began: std::sync::Mutex<Vec<tokio::time::Instant>>,
    /// While set, a grant request parks in a future that never resolves.
    reserve_hangs: std::sync::atomic::AtomicBool,
    /// How many grants are accepted before the rest are refused.
    accepted: usize,
    /// While set, a refused grant is a lost peer — a transport failure —
    /// rather than an explicit stream-accept refusal the leader retries.
    refusals_are_losses: std::sync::atomic::AtomicBool,
}

/// Stands in for one open grant stream and records when it closes.
struct GrantStreamProbe {
    /// Participant that accepted the grant.
    worker: NodeId,
    /// Grant identity the participant minted.
    reservation_id: String,
    /// Log the close is recorded into.
    released: Arc<std::sync::Mutex<Vec<(NodeId, String)>>>,
}

impl Drop for GrantStreamProbe {
    /// Records the close exactly as a follower would observe the stream end.
    fn drop(&mut self) {
        if let Ok(mut released) = self.released.lock() {
            released.push((self.worker, std::mem::take(&mut self.reservation_id)));
        }
    }
}

impl ReservingTransport {
    /// Builds a transport accepting exactly `accepted` grants.
    fn new(accepted: usize) -> Self {
        Self {
            reserved: std::sync::Mutex::new(Vec::new()),
            released: Arc::default(),
            began: std::sync::Mutex::new(Vec::new()),
            reserve_hangs: std::sync::atomic::AtomicBool::new(false),
            accepted,
            refusals_are_losses: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Makes every later refused grant fail as a lost peer would.
    fn lose_refused_peers(&self) {
        self.refusals_are_losses
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Makes every later grant request park forever instead of answering.
    fn hang_reserves(&self) {
        self.reserve_hangs
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Returns the monotonic instant each peer call began at.
    fn call_instants(&self) -> Vec<tokio::time::Instant> {
        self.began.lock().expect("call log is readable").clone()
    }

    /// Records that one peer call is starting now.
    fn record_call(&self) {
        self.began
            .lock()
            .expect("call log is writable")
            .push(tokio::time::Instant::now());
    }

    /// Returns the participants a grant was requested from.
    fn reserves(&self) -> Vec<NodeId> {
        self.reserved
            .lock()
            .expect("reserve log is readable")
            .clone()
    }

    /// Returns the grants closed so far, participant and grant identity.
    fn releases(&self) -> Vec<(NodeId, String)> {
        self.released
            .lock()
            .expect("release log is readable")
            .clone()
    }
}

#[async_trait]
impl super::super::dispatcher::OraclePeerTransport for ReservingTransport {
    /// Accepts the first `accepted` grants and refuses the rest.
    ///
    /// A refusal is an explicit stream-accept rejection unless the
    /// transport was told to lose refused peers. An accepted grant carries
    /// a probe that records when the leader closes it.
    ///
    /// # Errors
    ///
    /// Returns [`super::super::dispatcher::DispatchError::Unavailable`] for
    /// a refused grant once refused peers are lost.
    async fn reserve(
        &self,
        worker: NodeId,
        _request: ReserveNodeSlotsRequest,
    ) -> Result<
        Result<
            super::super::dispatcher::ParticipantGrant,
            wyrd_spec::vala::api::ReservationRejected,
        >,
        super::super::dispatcher::DispatchError,
    > {
        self.record_call();
        let ordinal = {
            let mut reserved = self.reserved.lock().expect("reserve log is writable");
            let ordinal = reserved.len();
            reserved.push(worker);
            ordinal
        };
        if self.reserve_hangs.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if ordinal >= self.accepted
            && self
                .refusals_are_losses
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(super::super::dispatcher::DispatchError::Unavailable);
        }
        if ordinal >= self.accepted {
            return Ok(Err(wyrd_spec::vala::api::ReservationRejected {
                retry_after_ms: 1_000,
            }));
        }
        let reservation_id = Uuid::from_u128(200 + ordinal as u128);
        Ok(Ok(super::super::dispatcher::ParticipantGrant::new(
            wyrd_spec::vala::api::ReservationId::new(reservation_id),
            Box::new(GrantStreamProbe {
                worker,
                reservation_id: reservation_id.to_string(),
                released: Arc::clone(&self.released),
            }),
        )))
    }

    /// Never reached: this transport exists for reservation ownership only.
    async fn execute(
        &self,
        _worker: NodeId,
        _request: wyrd_spec::vala::api::ExecuteFragmentRequest,
    ) -> Result<
        super::super::dispatcher::WorkerAttemptStream,
        super::super::dispatcher::DispatchError,
    > {
        unreachable!("the reservation owner never dispatches a fragment")
    }
}

/// Everything one reservation-lifecycle assertion needs, composed once.
struct ReservationFixture {
    /// The graph fixture supplying the supervisor and execution handle.
    graph: GraphFixture,
    /// The recording transport every reserve and release is issued through.
    transport: Arc<ReservingTransport>,
    /// The two remote participants this attempt may address.
    remote: Vec<(Url, super::super::dispatcher::DispatchCandidate)>,
    /// The graph's lifecycle, owned by the fixture as a stream would own it.
    lifecycle: AnalyticalGraphLifecycle,
    /// Process root the registered graph's envelope was admitted from.
    ///
    /// Retained because releasing the graph returns the envelope to *this*
    /// root; dropping it early would make every ownership assertion vacuous.
    _oracle: OracleResources,
}

impl ReservationFixture {
    /// Starts one graph lifecycle over a transport with the given behavior.
    ///
    /// # Panics
    ///
    /// Panics when the fixture endpoints are not valid URLs, which would
    /// make every assertion below vacuous.
    fn start(accepted: usize, expires_at: DateTime<Utc>) -> Self {
        Self::start_bounded(
            accepted,
            expires_at,
            tokio::time::Instant::now() + Duration::from_mins(1),
        )
    }

    /// Starts one graph lifecycle bounded by an explicit monotonic deadline.
    ///
    /// # Panics
    ///
    /// Panics when the fixture endpoints are not valid URLs, which would
    /// make every assertion below vacuous.
    fn start_bounded(
        accepted: usize,
        expires_at: DateTime<Utc>,
        deadline: tokio::time::Instant,
    ) -> Self {
        let graph = GraphFixture::new(Utc::now());
        let transport = Arc::new(ReservingTransport::new(accepted));
        let directory = Arc::new(
            super::super::dispatcher::OraclePeerTransportDirectory::new_for_test(
                graph.node_id,
                Arc::clone(&transport) as Arc<dyn super::super::dispatcher::OraclePeerTransport>,
            ),
        );
        let remote = [
            (31_u128, 5_u64, "https://follower-a.invalid/"),
            (32, 6, "https://follower-b.invalid/"),
        ]
        .into_iter()
        .map(|(node, fence, endpoint)| {
            (
                Url::parse(endpoint).expect("a fixture endpoint is a valid URL"),
                super::super::dispatcher::DispatchCandidate {
                    node_id: NodeId::new(Uuid::from_u128(node)),
                    role: wyrd_spec::vala::api::ClusterRole::Oracle,
                    worker_fence: fence,
                    endpoint: Some(endpoint.to_owned()),
                },
            )
        })
        .collect::<Vec<_>>();
        // Registered exactly as production registers, because the graph
        // entry is the lifecycle registry: a lifecycle with no entry could
        // not move its graph to draining or retain a failed cleanup.
        let oracle = fixture_oracle_role();
        let resources = oracle
            .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Analytical, 8))
            .expect("an idle Oracle admits one analytical query");
        let runtime = resources.execution().clone();
        let graph_guard = graph
            .supervisor
            .register_graph(graph.graph, resources, runtime)
            .map_err(|(_, error)| error)
            .expect("an empty supervisor registers one graph");
        let lifecycle = AnalyticalGraphLifecycle::start(
            graph.graph,
            Arc::clone(&graph.supervisor),
            Some(directory),
            remote.clone(),
            ReserveNodeSlotsRequest {
                query_id: QueryId::new(graph.graph.public_query_id.as_uuid()),
                leader_node_id: graph.leader_node_id,
                leader_fencing_token: graph.leader_fence,
                expires_at,
                graph: AnalyticalGraphRef {
                    public_query_id: graph.graph.public_query_id.as_uuid(),
                    datafusion_query_id: graph.graph.datafusion_query_id.as_uuid(),
                },
            },
            deadline,
            AnalyticalGraphLifecycleOwners {
                attempt: None,
                graph_guard: Some(graph_guard),
            },
        )
        .expect("the registered graph accepts one lifecycle");
        Self {
            graph,
            transport,
            remote,
            lifecycle,
            _oracle: oracle,
        }
    }

    /// Counts the graphs this fixture's supervisor retains cleanup for.
    fn draining(&self) -> usize {
        self.graph
            .supervisor
            .draining_graphs()
            .expect("the draining registry is readable")
    }

    /// Builds a resolver over this graph's own participant cell.
    fn resolver(&self) -> AnalyticalChannelResolver {
        AnalyticalChannelResolver::new(
            Arc::new(AnalyticalCoordinatorIdentity {
                source_node_id: self.graph.node_id,
                source_fence: self.graph.fence,
                tenant_id: self.graph.tenant_id,
                graph: self.graph.graph,
                snapshot_digest: "fixture-snapshot".to_owned(),
                attempt: 0,
                reservation_id: String::new(),
                permission_digest: "fixture-permissions".to_owned(),
            }),
            BifrostPeerTls::unreachable_for_test(),
            self.lifecycle.participants(),
            AnalyticalStageSigning {
                absolute_deadline_ms: self.graph.deadline_ms,
                ticket_ttl: chrono::Duration::seconds(30),
            },
        )
    }
}

/// Yields until every already-runnable peer task has run.
///
/// A queued admission is a peer of the test task, so a plain assertion
/// after a release would race it. This drains the ready queue instead of
/// sleeping, which keeps every assertion below deterministic.
async fn settle_lifecycle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// Nothing is reserved until selection becomes irreversible.
///
/// Planning, an unsupported physical shape, and a no-exchange fallback all
/// leave the lifecycle unsignalled, so no follower is charged for a plan
/// that may never be selected — and the cell every channel resolves through
/// fails closed rather than dialing while it is unset.
///
/// # Panics
///
/// Panics when a reserve is issued early or an unset cell resolves.
async fn assert_nothing_reserved_before_selection(fixture: &ReservationFixture) {
    settle_lifecycle().await;
    assert!(
        fixture.transport.reserves().is_empty(),
        "nothing is reserved before selection is final"
    );
    assert!(
        fixture.lifecycle.participants().get().is_none(),
        "the graph's participant cell is unset while nothing is reserved"
    );
    let Err(unresolved) = fixture.resolver().resolve(&fixture.remote[0].0) else {
        panic!("an unpublished cut resolves to no destination");
    };
    assert!(
        unresolved
            .to_string()
            .contains("no published participant cut"),
        "resolution fails closed on the unset cell rather than dialing: {unresolved}"
    );
}

/// One reserve per participant, all acknowledged before the cut exists.
///
/// # Panics
///
/// Panics when a participant is reserved more than once, when the published
/// cut does not carry the follower's own reservation identity, or when a
/// repeated publish charges a follower again.
async fn assert_reserved_once_and_published(fixture: &mut ReservationFixture) {
    let url = fixture.remote[0].0.clone();
    fixture
        .lifecycle
        .publish_participants()
        .await
        .expect("every participant accepts its reservation");
    assert_eq!(
        fixture.transport.reserves(),
        vec![fixture.remote[0].1.node_id, fixture.remote[1].1.node_id],
        "each remote participant receives exactly one reserve"
    );
    let published = fixture
        .lifecycle
        .participants()
        .get()
        .cloned()
        .expect("the complete cut is published before any dispatch");
    assert_eq!(
        published
            .destination(&url)
            .expect("the reserved participant is in the published cut")
            .reservation_id,
        Uuid::from_u128(200).to_string(),
        "the follower's own server-generated reservation is carried unchanged"
    );
    assert!(
        fixture.resolver().resolve(&url).is_ok(),
        "a published cut resolves the destination it authorizes"
    );
    fixture
        .lifecycle
        .publish_participants()
        .await
        .expect("republishing the same cut is idempotent");
    settle_lifecycle().await;
    assert_eq!(
        fixture.transport.reserves().len(),
        2,
        "a repeated publish charges no participant a second time"
    );
}

/// A lost participant after an acceptance returns exactly what was taken.
///
/// # Panics
///
/// Panics when the attempt is not refused, when a release is inexact, when
/// a partial cut is published, or when acknowledged cleanup is retained.
async fn assert_partial_reservation_releases_exactly(expires_at: DateTime<Utc>) {
    let mut refused = ReservationFixture::start(1, expires_at);
    refused.transport.lose_refused_peers();
    let error = refused
        .lifecycle
        .publish_participants()
        .await
        .expect_err("a declined participant fails the attempt");
    assert!(
        matches!(error, BifrostError::QueryAdmissionRejected),
        "a declined participant is an admission refusal: {error:?}"
    );
    assert_eq!(
        refused.transport.releases(),
        vec![(
            refused.remote[0].1.node_id,
            Uuid::from_u128(200).to_string()
        )],
        "exactly the one accepted reservation is returned"
    );
    assert!(
        refused.lifecycle.participants().get().is_none(),
        "a partial reservation publishes no cut, so nothing may be dispatched"
    );
    settle_lifecycle().await;
    assert!(
        refused.graph.execution_handle().is_healthy(),
        "closing the taken grants leaves no retained cleanup"
    );
}

/// An explicit capacity refusal releases the round, waits its hint, and
/// places the graph again until the deadline leaves no room.
///
/// The first participant accepts and the second refuses with a one-second
/// hint; every later reserve is refused. On paused time the leader must
/// release the one acceptance before waiting, retry after exactly each
/// hint, and stop at the first wake the 2.5-second deadline cannot hold.
///
/// # Panics
///
/// Panics when the round is not released before the wait, a retry is
/// early, late, or missing, or the attempt outlives its deadline.
async fn assert_refused_round_retries_within_deadline(expires_at: DateTime<Utc>) {
    let started = tokio::time::Instant::now();
    let mut refused =
        ReservationFixture::start_bounded(1, expires_at, started + Duration::from_millis(2_500));
    let error = refused
        .lifecycle
        .publish_participants()
        .await
        .expect_err("a participant that stays full exhausts the deadline");
    assert!(
        matches!(error, BifrostError::QueryAdmissionRejected),
        "exhausted capacity is an admission refusal: {error:?}"
    );
    assert_eq!(
        refused.transport.reserves().len(),
        4,
        "two participants in the first round, then one refused retry per hint"
    );
    assert_eq!(
        refused.transport.releases(),
        vec![(
            refused.remote[0].1.node_id,
            Uuid::from_u128(200).to_string()
        )],
        "the refused round's one acceptance is returned before the wait"
    );
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(2),
        "the leader waits exactly each refusal's hint and no wake past its deadline"
    );
    assert!(
        refused.lifecycle.participants().get().is_none(),
        "a refused placement publishes no cut"
    );
}

/// The participant cut is reserved exactly once, immediately before dispatch.
///
/// Four orderings are load-bearing and none is observable from the
/// reservation count alone. Nothing is reserved until selection is final.
/// The graph-owned cut cell stays unset until *every* participant has
/// accepted, so no channel resolves against a partial cut and none is dialed
/// while it is unset. A loss after earlier acceptances closes exactly the
/// grants that were taken and publishes nothing; an explicit capacity
/// refusal also closes its round before the leader waits its hint and
/// retries within the deadline.
///
/// # Panics
///
/// Panics when a grant is taken early, taken twice, published partially,
/// or closed inexactly.
#[tokio::test(start_paused = true)]
async fn participant_cut_is_reserved_once_immediately_before_dispatch() {
    let expires_at = Utc::now() + chrono::Duration::seconds(60);
    let mut selected = ReservationFixture::start(2, expires_at);
    assert_nothing_reserved_before_selection(&selected).await;
    assert_reserved_once_and_published(&mut selected).await;
    drop(selected);
    assert_partial_reservation_releases_exactly(expires_at).await;
    assert_refused_round_retries_within_deadline(expires_at).await;
}

/// Cancelling the graph while the leader waits a capacity hint stops the
/// retry: the refused round stays released and nothing is placed again.
///
/// The first participant accepts and the second refuses with a one-second
/// hint. The graph is cancelled while the leader waits that hint, far
/// inside a ten-minute deadline.
///
/// # Panics
///
/// Panics when the attempt does not end at once, when a second round is
/// reserved, when the round's acceptance is not returned exactly once, or
/// when a cut is published.
#[tokio::test(start_paused = true)]
async fn cancellation_during_peer_capacity_wait_stops_retry() {
    let mut fixture = ReservationFixture::start_bounded(
        1,
        Utc::now() + chrono::Duration::seconds(60),
        tokio::time::Instant::now() + Duration::from_mins(10),
    );
    let participants = fixture.lifecycle.participants();
    let publish = fixture.lifecycle.publish_participants();
    tokio::pin!(publish);
    assert!(
        futures_util::poll!(publish.as_mut()).is_pending(),
        "the refused round parks on its capacity hint"
    );
    assert_eq!(
        fixture.transport.reserves().len(),
        2,
        "the first round reserves both participants and the second refuses"
    );
    assert_eq!(
        fixture.transport.releases().len(),
        1,
        "the refused round is released before the leader waits its hint"
    );
    fixture
        .graph
        .supervisor
        .graph_cancellation(fixture.graph.graph)
        .expect("the registered graph owns a cancellation child")
        .expect("the registered graph owns a cancellation child")
        .cancel();
    let cancelled_at = tokio::time::Instant::now();
    let refused = publish
        .await
        .expect_err("a cancelled placement cannot publish a cut");
    assert!(
        matches!(refused, BifrostError::QueryAdmissionRejected),
        "a cancelled wait takes the existing refusal path: {refused:?}"
    );
    assert_eq!(
        tokio::time::Instant::now(),
        cancelled_at,
        "cancellation ends the wait at once, not at the hint"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    settle_lifecycle().await;
    assert_eq!(
        fixture.transport.reserves().len(),
        2,
        "no participant is reserved again after cancellation"
    );
    assert_eq!(
        fixture.transport.releases(),
        vec![(
            fixture.remote[0].1.node_id,
            Uuid::from_u128(200).to_string()
        )],
        "the round's one acceptance is returned exactly once"
    );
    assert!(
        participants.get().is_none(),
        "a cancelled placement publishes no cut"
    );
}
