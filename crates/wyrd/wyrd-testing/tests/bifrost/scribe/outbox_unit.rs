#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use arrow::array::{Array as _, AsArray as _};
    use arrow::ipc::reader::StreamReader;
    use bifrost_oracle::catalog::{TableRef, TableUid};
    use bifrost_oracle::cluster::BifrostPeerTls;
    use bifrost_oracle::cluster::{ClusterRegistry, ClusterSnapshot};
    use bifrost_oracle::contracts::{FrameAdmission, Scribe, ScribeError, ScribeIngressFrame};
    use bifrost_oracle::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES;
    use chrono::Utc;
    use wyrd_dev_fixtures::peer_ca::BifrostPeerCa;
    use wyrd_runtime::audit::AuditStage;
    use wyrd_runtime::outbox::OutboxSink as _;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PLATFORM_AUDIT_PRINCIPAL, PrincipalId, PrincipalKindTag};
    use wyrd_spec::card::drift::DriftMethod;
    use wyrd_spec::card::verifier::Check;
    use wyrd_spec::gateway::{GatewayCaptureMode, GatewayPayloadField};
    use wyrd_spec::ids::{CardUid, ExecutionId, FeatureName};
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::{
        AuditEvent, AuditOutcome, ClusterCapabilities, ClusterNodeKey, ClusterRole,
        ClusterRoleLease, NodeId, ScribeCapabilitiesV1,
    };
    use wyrd_spec::verification::TaskId;
    use wyrd_spec::verification::execution::{
        ExecutedOutcome, ExecutedRequirement, RequirementDetail, RequirementOutcome,
        RequirementResult,
    };
    use wyrd_spec::verification::{
        DriftReport, DriftVerdict, DriftWindow, FeatureDriftReport, VerificationVerdict,
    };
    use wyrd_tonic::tonic::{Code, Request, Response, Status};
    use wyrd_tonic::wyrd::v1::scribe_capture_peer_service_server::{
        ScribeCapturePeerService, ScribeCapturePeerServiceServer,
    };
    use wyrd_tonic::wyrd::v1::{IngestCaptureRequest, IngestCaptureResponse};

    use wyrd_telemetry::{TenantSpanRoute, TenantSpanSink as _};
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

    use arrow::compute::concat_batches;
    use base64::Engine as _;
    use bifrost_oracle::tables::staged::StagedRow;
    use wyrd_server_outbox::scribe_outbox::{
        FRAMES_IN_FLIGHT, FramePayload, PEER_SUBMIT_TIMEOUT, Part, SCRIBE_DELIVERIES, SCRIBE_LANES,
        SCRIBE_WRITERS, ScribeBatch, ScribeOutbox, ScribePeers, ScribeRefusal, ScribeRoute,
        ScribeSink, ScribeTable, ScribeWrite, ServerSpanSink, TENANT_SPAN_PERMITS, payload_ipc,
    };
    use wyrd_spec::vala::{ACT_PRINCIPAL_ID, SUB_PRINCIPAL_ID};

    use wyrd_server::grpc::capture_peer::ScribeCapturePeerGrpc;
    use wyrd_server_gateway::capture::call_capture_from_facts;
    use wyrd_server_gateway::capture::capture_fixtures::{facts, policy};
    use wyrd_server_outbox::CallCapture;
    use wyrd_server_outbox::recording::{Received, RecordingScribe, TableGate};
    use wyrd_server_verification::results::{InputRecord, ResultPayloadBuilder, ResultRun};
    use wyrd_spec::storage::{
        ObjectDetail, ObjectFact, ObjectOrigin, ObjectState, StorageBackendKind,
    };

    /// One validated `Metadata` capture for `tenant`: a call row naming its
    /// own admitting request and one attempt span.
    ///
    /// # Panics
    ///
    /// Panics when the fixed facts do not project.
    fn capture(tenant: DataTenantId) -> CallCapture {
        let mut facts = facts(policy(GatewayCaptureMode::Metadata, &[]));
        facts.tenant = tenant;
        call_capture_from_facts(facts).expect("metadata projects")
    }

    /// Captures waiting for their objects hold back neither their tenant's
    /// other lanes nor another tenant, even with more of them than writers,
    /// and none is delivered early. Once the objects are given up,
    /// each call is recorded without any reference to them.
    ///
    /// # Panics
    ///
    /// Panics when a decision or call is not recorded in time, a waiting call
    /// is recorded early, or a row references an object that was not stored.
    #[tokio::test]
    async fn waiting_captures_hold_back_no_other_lane() {
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(scribe.clone(), None);
        let tenants: Vec<_> = std::iter::repeat_with(DataTenantId::new_v7)
            .take(SCRIBE_WRITERS + 1)
            .collect();
        let mut waiting = Vec::new();
        let mut held = Vec::new();
        for tenant in &tenants {
            let mut facts = facts(policy(
                GatewayCaptureMode::Payload,
                &[GatewayPayloadField::Request],
            ));
            facts.tenant = *tenant;
            let mut call = call_capture_from_facts(facts).expect("payload projects");
            let weight = call.content_bytes();
            waiting.push(call.defer_objects().expect("the request holds an image"));
            assert_eq!(
                call.content_bytes(),
                weight,
                "waiting objects stay accounted"
            );
            let call = ScribeWrite::from(call);
            held.push(ScribeSink::lane(&call));
            assert!(outbox.stage(*tenant, call));
        }
        for (tenant, held) in tenants.iter().zip(held) {
            let elsewhere = std::iter::repeat_with(|| ScribeWrite::from(decision("gateway.chat")))
                .take(256)
                .find(|write| ScribeSink::lane(write) != held)
                .expect("some decision takes another lane");
            assert!(outbox.stage(*tenant, elsewhere));
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while scribe.audit_decisions().len() < tenants.len() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("every decision is recorded while the captures wait");
        assert_eq!(outbox.pending(), tenants.len());
        assert!(scribe.calls().is_empty(), "no waiting call is recorded");

        drop(waiting);
        let deadline = Instant::now() + Duration::from_secs(10);
        assert_eq!(outbox.settle(deadline).await, 0);
        assert_eq!(scribe.calls().len(), tenants.len());
        assert!(
            !scribe.published().contains("sha256:"),
            "no row references an object that was never stored"
        );
    }

    /// A fresh Card UID.
    ///
    /// # Panics
    ///
    /// Panics when a v7 UUID is not a Card UID.
    fn uid() -> CardUid {
        CardUid::from_uuid(uuid::Uuid::now_v7()).expect("uid")
    }

    /// A fresh subject judged by the tenant SYSTEM principal.
    fn background() -> Attribution {
        Attribution::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalId::new(uuid::Uuid::now_v7()),
        )
    }

    /// One unscored Drift judgment of `subject` by a fresh Verifier: its
    /// summary row only, attributed to `attribution`.
    ///
    /// # Panics
    ///
    /// Panics when the payload does not build.
    fn result(subject: &CardUid, attribution: Attribution) -> ScribeWrite {
        drift_result(subject, attribution, 0, 0)
    }

    /// One failed Drift judgment of `subject` by a fresh Verifier whose one
    /// requirement scored `features` features, named `f0000`, `f0001`, ...,
    /// and gives a reason of `reason_bytes` characters, attributed to
    /// `attribution`.
    ///
    /// # Panics
    ///
    /// Panics when the payload does not build.
    fn drift_result(
        subject: &CardUid,
        attribution: Attribution,
        features: usize,
        reason_bytes: usize,
    ) -> ScribeWrite {
        execution_result(
            ExecutionId::new_v7(),
            subject,
            attribution,
            features,
            reason_bytes,
        )
    }

    /// [`drift_result`] as the judgment of execution `execution_id`.
    ///
    /// # Panics
    ///
    /// Panics when the payload does not build.
    fn execution_result(
        execution_id: ExecutionId,
        subject: &CardUid,
        attribution: Attribution,
        features: usize,
        reason_bytes: usize,
    ) -> ScribeWrite {
        let verifier = uid();
        let now = Utc::now();
        let window = DriftWindow {
            start: now - chrono::Duration::hours(1),
            end: now,
        };
        let features = (0..features)
            .map(|feature| {
                let name = FeatureName::new(format!("f{feature:04}")).expect("feature name");
                let report = FeatureDriftReport {
                    feature: name.clone(),
                    score: Some(0.4),
                    threshold: Some(0.2),
                    verdict: DriftVerdict::Drift,
                    evidence: None,
                };
                (name, report)
            })
            .collect();
        let outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Failed,
            requirements: vec![ExecutedRequirement {
                result: RequirementResult {
                    id: TaskId::new("drift").expect("task id"),
                    step: None,
                    item_index: None,
                    iteration_index: None,
                    statement: "drift".to_owned(),
                    outcome: RequirementOutcome::Failed,
                    reason: "x".repeat(reason_bytes),
                    actual: None,
                    citations: Vec::new(),
                    rejected_citations: Vec::new(),
                    data: None,
                    detail: Some(RequirementDetail::Drift(DriftReport {
                        method: DriftMethod::Psi,
                        features,
                        verdict: DriftVerdict::Drift,
                    })),
                },
                check: serde_json::from_value::<Check>(serde_json::json!({
                    "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": true
                }))
                .expect("assert check decodes"),
                provenance: None,
                tool_calls: Vec::new(),
            }],
            steps: Vec::new(),
            evidence: std::collections::BTreeMap::new(),
        };
        let payload = ResultPayloadBuilder::new(
            ResultRun {
                execution_id,
                run_id: None,
                verifier_version: "1.0.0",
                card_uid: subject,
                subject: None,
                owner_card_uid: None,
                group_id: None,
                deployment_environment: None,
                binding_id: None,
                trigger: None,
                window: Some(&window),
            },
            &verifier,
            now,
            now,
        )
        .build(&outcome)
        .expect("a Drift result builds");
        ScribeWrite::Result {
            payload,
            attribution,
            acked: Mutex::new(None),
        }
    }

    /// Waits for everything staged on `outbox` to be written or consumed.
    ///
    /// # Panics
    ///
    /// Panics when items remain after ten seconds.
    async fn settle(outbox: &ScribeOutbox) {
        let deadline = Instant::now() + Duration::from_secs(10);
        assert_eq!(outbox.settle(deadline).await, 0, "the outbox settles");
    }

    /// Proves one tenant slice becomes one frame per destination whatever
    /// its callers: three direct results of one run attribution are one
    /// output frame and one summary frame scoped to the Cards verified, two
    /// calls of different callers admitted under different requests share
    /// one row frame and one span frame, every row carrying its own write's
    /// subject and actor and naming its own admitting request, and the
    /// summary frame is submitted last although it was staged first. Every frame names the no-caller
    /// marker as its transport principal; the verified pairs live on the rows.
    /// The capture frames share a phase and arrive in either order. The
    /// slice is written straight through the sink, since the outbox spreads
    /// different calls over lanes.
    ///
    /// # Panics
    ///
    /// Panics when the write fails or the frames, the summary's position,
    /// rows, requests, or attribution differ.
    #[tokio::test]
    async fn writes_group_by_destination_whatever_their_attribution() {
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let attribution = background();
        let subjects = [uid(), uid(), uid()];
        let mut slice: Vec<ScribeWrite> = subjects
            .iter()
            .map(|subject| result(subject, attribution))
            .collect();
        let callers = [background(), background()];
        for caller in callers {
            let mut facts = facts(policy(GatewayCaptureMode::Metadata, &[]));
            facts.tenant = tenant;
            facts.attribution = caller;
            slice.push(
                call_capture_from_facts(facts)
                    .expect("metadata projects")
                    .into(),
            );
        }
        outbox
            .sink()
            .write(tenant, uuid::Uuid::now_v7(), &slice)
            .await
            .expect("the slice is written");

        let received = scribe.received();
        let mut frames = received
            .iter()
            .map(|frame| (frame.table.as_str(), frame.rows))
            .collect::<Vec<_>>();
        frames[..3].sort_unstable();
        assert_eq!(
            frames,
            [
                ("bifrost.gateway.calls", 2),
                ("bifrost.traces.spans", 2),
                ("bifrost.verification.execution_outputs", 3),
                ("bifrost.verification.results", 3),
            ]
        );
        let (judgments, captures): (Vec<_>, Vec<_>) = received
            .iter()
            .partition(|frame| frame.table.starts_with("bifrost.verification."));
        for frame in captures {
            assert_eq!(frame.pairs, callers, "{}", frame.table);
            assert!(frame.card_scope.is_empty());
        }
        let requests = scribe
            .calls()
            .iter()
            .map(|row| row["request_id"].as_str().expect("request_id").to_owned())
            .collect::<HashSet<_>>();
        assert_eq!(requests.len(), 2, "each row names its own request");
        for frame in judgments {
            assert_eq!(frame.pairs, [attribution; 3], "{}", frame.table);
            assert_eq!(
                frame.card_scope.iter().collect::<HashSet<_>>(),
                subjects.iter().collect::<HashSet<_>>()
            );
        }
        assert!(received.iter().all(|frame| frame.tenant == tenant));
        assert!(
            received
                .iter()
                .all(|frame| frame.principal == PLATFORM_AUDIT_PRINCIPAL)
        );
        assert!(
            received
                .iter()
                .all(|frame| frame.batch_id.get_version_num() == 7)
        );
    }

    /// One allowed decision for `operation` in a fresh request, attributed
    /// to a fresh principal.
    fn decision(operation: &str) -> AuditEvent {
        decision_in(RequestId::now_v7(), operation)
    }

    /// One allowed decision for `operation` made while serving `request`,
    /// attributed to a fresh principal.
    fn decision_in(request: RequestId, operation: &str) -> AuditEvent {
        AuditEvent::new(
            request,
            None,
            operation.to_owned(),
            "bifrost".to_owned(),
            None,
            Attribution::direct(PrincipalId::new(uuid::Uuid::now_v7())),
            PrincipalKindTag::User,
            operation.to_owned(),
            AuditOutcome::Allowed,
        )
    }

    /// Proves one gateway call's audit decision and capture share a Scribe
    /// lane while different calls spread over several, writes that carry no
    /// request take lane 0, and a capture weighs at least its captured
    /// payload text while a metadata capture holds none.
    ///
    /// # Panics
    ///
    /// Panics when a call's writes split across lanes, calls do not spread,
    /// or a weight differs.
    #[test]
    fn a_calls_writes_share_a_lane_and_calls_spread() {
        let selected = facts(policy(
            GatewayCaptureMode::Payload,
            &[GatewayPayloadField::Request],
        ));
        let mut event = decision("gateway.chat");
        event.request_id = selected.request_id.clone();
        let mut call = call_capture_from_facts(selected).expect("payload projects");
        let content = call.content_bytes();
        assert!(content > 0, "the selected request is accounted");
        let _waiting = call.defer_objects().expect("the request holds an image");
        let call = ScribeWrite::from(call);
        assert_eq!(
            ScribeSink::lane(&call),
            ScribeSink::lane(&ScribeWrite::from(event))
        );
        assert_eq!(ScribeSink::weight(&call), content);
        assert_eq!(
            ScribeSink::weight(&ScribeWrite::from(capture(DataTenantId::new_v7()))),
            0
        );

        let lanes: BTreeSet<u64> = (0..64)
            .map(|_| {
                ScribeSink::lane(&ScribeWrite::from(decision("gateway.chat"))) % SCRIBE_LANES as u64
            })
            .collect();
        assert!(lanes.len() > 1, "one tenant's calls spread over lanes");
        assert_eq!(ScribeSink::lane(&ScribeWrite::Audit(None)), 0);
    }

    /// A queued execution's inputs record never takes the pull request
    /// history lane, so held PR history never delays verification
    /// admission, and every submission under one key keeps one lane, so its
    /// retries are acknowledged in arrival order.
    ///
    /// # Panics
    ///
    /// Panics when a queued inputs record selects the history lane or one
    /// key's records are split across lanes.
    #[tokio::test]
    async fn queued_inputs_stay_off_the_history_lane() {
        use wyrd_sql::WyrdPostgres;
        use wyrd_sql::queries::verifier_executions::{Admission, Submission};

        use wyrd_server_outbox::PULL_REQUEST_HISTORY_LANE;
        use wyrd_server_verification::submissions::test_submissions as submissions;
        use wyrd_server_verification::submissions::{Queued, SubmissionSink, handoff};

        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let queue = SubmissionSink::outbox(
            WyrdPostgres::from_pools(pool, None),
            ScribeSink::bounded_outbox(
                None,
                BIFROST_INGEST_REQUEST_LIMIT_BYTES,
                ScribeSink::DEFAULT_LIMITS,
                None,
                None,
            ),
        );
        let lane = |submission: Submission| {
            let ScribeWrite::ExecutionInputs {
                row, attribution, ..
            } = direct_inputs(submission.execution_id, background())
            else {
                unreachable!("direct_inputs builds an inputs record");
            };
            let write = ScribeWrite::ExecutionInputs {
                row,
                attribution,
                queued: Some(handoff(
                    queue.reserve(1).expect("an empty queue admits one"),
                    Queued {
                        admission: Admission::Submitted(submission),
                        claim: None,
                        reply: None,
                    },
                )),
            };
            ScribeSink::lane(&write) % SCRIBE_LANES as u64
        };
        let mut homes: HashMap<String, u64> = HashMap::new();
        for submission in submissions(256, Some(31)) {
            let key = submission.key.as_ref().expect("keyed").key.clone();
            let lane = lane(submission);
            assert_ne!(
                lane, PULL_REQUEST_HISTORY_LANE,
                "a keyed submission took PR history"
            );
            assert_eq!(*homes.entry(key).or_insert(lane), lane, "a key was split");
        }
        for submission in submissions(256, None) {
            assert_ne!(
                lane(submission),
                PULL_REQUEST_HISTORY_LANE,
                "an unkeyed submission took PR history"
            );
        }
    }

    /// One direct execution's inputs record with no declarations, attributed
    /// to `attribution` and queueing nothing.
    ///
    /// # Panics
    ///
    /// Panics when the record does not build.
    fn direct_inputs(execution_id: ExecutionId, attribution: Attribution) -> ScribeWrite {
        let (verifier, subject, now) = (uid(), uid(), Utc::now());
        let row = ResultPayloadBuilder::new(
            ResultRun {
                execution_id,
                run_id: None,
                verifier_version: "1.0.0",
                card_uid: &subject,
                subject: None,
                owner_card_uid: None,
                group_id: None,
                deployment_environment: None,
                binding_id: None,
                trigger: None,
                window: None,
            },
            &verifier,
            now,
            now,
        )
        .inputs(InputRecord::Direct(&std::collections::BTreeMap::new()))
        .expect("a direct inputs record builds");
        ScribeWrite::ExecutionInputs {
            row,
            attribution,
            queued: None,
        }
    }

    /// One revision of `execution_id`'s state, and the receiver its
    /// acceptance fires.
    ///
    /// # Panics
    /// Panics when a fresh `UUIDv7` is not a valid Card UID, or a stand-in
    /// identity's static name or version fails to parse; neither happens.
    fn execution_state(
        execution_id: ExecutionId,
    ) -> (ScribeWrite, tokio::sync::oneshot::Receiver<()>) {
        execution_state_of(
            execution_id,
            wyrd_spec::verification::state::ExecutionState::fresh(),
        )
    }

    /// Revision 1 of `execution_id`'s `state`, and the receiver its
    /// acceptance fires.
    ///
    /// # Panics
    /// Panics when a fresh `UUIDv7` is not a valid Card UID, or a stand-in
    /// identity's static name or version fails to parse; neither happens.
    fn execution_state_of(
        execution_id: ExecutionId,
        state: wyrd_spec::verification::state::ExecutionState,
    ) -> (ScribeWrite, tokio::sync::oneshot::Receiver<()>) {
        let (verifier, subject) = (uid(), uid());
        let row = wyrd_server_verification::state::StateRow {
            execution_id,
            identity: wyrd_server_verification::state::stand_in_identity(&verifier, &subject),
            verifier_uid: verifier,
            card_uid: subject,
            owner_card_uid: None,
            run_id: None,
            deployment_environment: None,
            attribution: background(),
        };
        let (sender, acked) = tokio::sync::oneshot::channel();
        let write = ScribeWrite::ExecutionState {
            batch: uuid::Uuid::now_v7(),
            checkpoint: Arc::new(
                wyrd_server_verification::state::build_checkpoint(1, &state, &row)
                    .expect("the state prepares"),
            ),
            attribution: background(),
            acked: Mutex::new(Some(sender)),
        };
        (write, acked)
    }

    /// The staged rows of one Verifier or audit write.
    ///
    /// # Panics
    ///
    /// Panics when the write stages no rows.
    fn staged(write: &ScribeWrite) -> Vec<StagedRow> {
        match write {
            ScribeWrite::Result { payload, .. } => {
                payload.rows().iter().map(|row| row.row.clone()).collect()
            }
            ScribeWrite::ExecutionInputs { row, .. } => vec![row.row.clone()],
            ScribeWrite::Audit(Some(row)) => vec![row.clone()],
            _ => panic!("not a staged write"),
        }
    }

    /// Proves a staged audit or Verifier write is charged the memory its
    /// staged rows hold, and that a large output stays charged at least its
    /// value's bytes.
    ///
    /// # Panics
    ///
    /// Panics when a weight differs from its rows' owned memory or a large
    /// output is undercharged.
    #[test]
    fn staged_writes_charge_their_owned_memory() {
        for write in [
            result(&uid(), background()),
            direct_inputs(ExecutionId::new_v7(), background()),
            ScribeWrite::from(decision("cards.read")),
        ] {
            let owned: usize = staged(&write).iter().map(StagedRow::owned_bytes).sum();
            assert!(owned > 0);
            assert_eq!(ScribeSink::weight(&write), owned);
        }

        let reason = 64 * 1024;
        assert!(ScribeSink::weight(&drift_result(&uid(), background(), 0, reason)) > reason);
    }

    /// Proves a revision is charged the variable values it retains: a
    /// requirement settlement capturing a large actual value, data, and
    /// reason, and the terminal outcome repeating them, charge at least
    /// those bytes without any publication, so an outbox of exactly that
    /// charge refuses another reservation while the revision waits and
    /// admits one once it is written; the process memory ledger holds the
    /// same charge while it waits and nothing once it is written.
    ///
    /// # Panics
    ///
    /// Panics when the revision is undercharged, a reservation is admitted
    /// while it waits, none is once it is written, or the process ledger
    /// differs from the revision's charge.
    #[tokio::test]
    async fn checkpoint_charge_tracks_variable_settlements() {
        let value = 64 * 1024;
        let requirement = ExecutedRequirement {
            result: RequirementResult {
                id: TaskId::new("judge").expect("task id"),
                step: None,
                item_index: None,
                iteration_index: None,
                statement: "judge".to_owned(),
                outcome: RequirementOutcome::Passed,
                reason: "r".repeat(value),
                actual: Some(serde_json::Value::String("a".repeat(value))),
                citations: Vec::new(),
                rejected_citations: Vec::new(),
                data: Some(serde_json::Map::from_iter([(
                    "d".to_owned(),
                    serde_json::Value::String("d".repeat(value)),
                )])),
                detail: None,
            },
            check: serde_json::from_value::<Check>(serde_json::json!({
                "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": true
            }))
            .expect("assert check decodes"),
            provenance: None,
            tool_calls: Vec::new(),
        };
        let mut state = wyrd_spec::verification::state::ExecutionState::fresh();
        state
            .invocations
            .push(wyrd_spec::verification::state::InvocationRecord {
                sequence: 1,
                producer: wyrd_spec::verification::execution::Producer {
                    step_id: requirement.result.id.clone(),
                    item_index: None,
                    iteration_index: None,
                    attempt: 1,
                },
                settlement: Some(
                    wyrd_spec::verification::execution::InvocationSettlement::Requirement {
                        result: Box::new(requirement.clone()),
                    },
                ),
                tool_calls_spent: 0,
                released: false,
            });
        state.terminal = Some(wyrd_spec::verification::state::TerminalSelection {
            result_id: wyrd_spec::ids::VerificationResultId::new_v7(),
            started_at: Utc::now(),
            ended_at: Utc::now(),
            outcome: ExecutedOutcome {
                verdict: VerificationVerdict::Passed,
                requirements: vec![requirement],
                steps: Vec::new(),
                evidence: std::collections::BTreeMap::new(),
            },
        });
        let (write, acked) = execution_state_of(ExecutionId::new_v7(), state);
        let weight = ScribeSink::weight(&write);
        assert!(
            weight >= 6 * value,
            "a revision is charged its six {value}-byte values, not {weight}"
        );

        let scribe = Arc::new(TableGate::new(ScribeTable::ExecutionEvents));
        let memory = wyrd_runtime::resources::ByteLedger::new(u64::MAX);
        let outbox = ScribeSink::bounded_outbox(
            Some(ScribeRoute::Local(Arc::clone(&scribe) as _, None)),
            BIFROST_INGEST_REQUEST_LIMIT_BYTES,
            wyrd_runtime::outbox::OutboxLimits {
                items: 16,
                bytes: weight,
            },
            None,
            Some(&memory),
        );
        let tenant = DataTenantId::new_v7();
        outbox
            .reserve(1)
            .expect("an empty outbox admits the revision")
            .stage(tenant, write);
        let Err(refused) = outbox.reserve(1) else {
            panic!("a waiting revision holds its whole charge");
        };
        assert_eq!(refused.unit, "bytes");
        assert_eq!(
            memory.used(),
            weight as u64,
            "a waiting revision holds its charge on the process ledger"
        );
        scribe.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), acked)
            .await
            .expect("the revision is written")
            .expect("the revision is accepted");
        assert_eq!(
            outbox
                .settle(Instant::now() + Duration::from_secs(10))
                .await,
            0
        );
        outbox
            .reserve(1)
            .expect("a written revision releases its charge");
        assert_eq!(memory.used(), 0, "a written revision returns its bytes");
    }

    /// Proves cutting a mixed slice's frames into chunks copies no part: every
    /// chunk shares its frame's parts, the chunks' borrowed projections
    /// concatenate to the frame's own dense batch, and cutting the same frame
    /// again, as a retry does, yields the same rows, owners, and batches.
    ///
    /// # Panics
    ///
    /// Panics when a chunk copies its frame's parts or a chunk's rows,
    /// owners, or batch differ from the frame's or a retry's.
    #[test]
    fn borrowed_projection_preserves_mixed_rows_and_retry_frames() {
        let tenant = DataTenantId::new_v7();
        let slice = vec![
            ScribeWrite::from(decision("cards.read")),
            drift_result(&uid(), background(), 2, 3),
            ScribeWrite::from(decision("cards.write \u{e9}")),
            ScribeWrite::from(capture(tenant)),
            ScribeWrite::from(decision("cards.delete")),
        ];
        let mut lost = BTreeSet::new();
        let frames = ScribeSink::frames(&slice, usize::MAX, &mut lost);
        assert!(lost.is_empty());
        for frame in &frames {
            let table = frame.table.fqn();
            let whole = Part::dense(&frame.parts).expect("the frame projects");
            let chunks = ScribeSink::chunks(frame, 1);
            assert_eq!(chunks.len(), frame.parts.len(), "{table}");
            for chunk in &chunks {
                assert!(
                    Arc::ptr_eq(&chunk.parts, &frame.parts),
                    "{table}: a chunk shares its frame's parts"
                );
            }
            let cut = chunks
                .iter()
                .map(|chunk| Part::dense(chunk.rows()).expect("the chunk projects"))
                .collect::<Vec<_>>();
            assert_eq!(
                concat_batches(whole.schema_ref(), &cut).expect("chunks concatenate"),
                whole,
                "{table}"
            );
            let retry = ScribeSink::chunks(frame, 1);
            for (first, again) in chunks.iter().zip(&retry) {
                assert_eq!(first.range, again.range, "{table}");
                assert_eq!(first.owners, again.owners, "{table}");
                assert_eq!(
                    Part::dense(first.rows()).expect("projects"),
                    Part::dense(again.rows()).expect("projects"),
                    "{table}"
                );
            }
        }
    }

    /// Proves the frames of a mixed slice build every staged audit and
    /// Verifier row straight into one dense batch per destination: each
    /// encoded frame decodes to exactly the rows its writes' own one-row
    /// projections hold, in slice order with nulls and Variants intact, each
    /// attributed row followed by its own write's subject and actor, audit
    /// rows carrying none, and gateway captures keeping their bulk
    /// projection.
    ///
    /// # Panics
    ///
    /// Panics when a frame's destination, rows, order, values, owners, or
    /// attribution differ from the reference.
    #[test]
    fn dense_projection_preserves_records_and_attribution() {
        let tenant = DataTenantId::new_v7();
        let (first, second) = (background(), background());
        let slice = vec![
            ScribeWrite::from(decision("cards.read")),
            drift_result(&uid(), first, 2, 3),
            direct_inputs(ExecutionId::new_v7(), second),
            ScribeWrite::from(decision("cards.write \u{e9}")),
            result(&uid(), second),
            ScribeWrite::from(capture(tenant)),
        ];
        let mut lost = BTreeSet::new();
        let frames = ScribeSink::frames(&slice, usize::MAX, &mut lost);
        assert!(lost.is_empty());
        let mut seen = Vec::new();
        for frame in &frames {
            let table = frame.table.fqn();
            let chunks = ScribeSink::chunks(frame, usize::MAX);
            assert_eq!(chunks.len(), 1, "{table}");
            let mut streams = chunks[0]
                .encode(tenant, (uuid::Uuid::now_v7(), 0, 0), usize::MAX, false)
                .expect("the frame encodes");
            assert_eq!(streams.len(), 1, "{table}");
            let (batch, positions) = streams.remove(0);
            let FramePayload::Ipc(ipc) = batch.payload else {
                panic!("a peer frame carries its stream");
            };
            let decoded = StreamReader::try_new(std::io::Cursor::new(ipc.to_vec()), None)
                .expect("the stream opens")
                .map(|batch| batch.expect("the stream decodes"))
                .collect::<Vec<_>>();
            let decoded = concat_batches(decoded[0].schema_ref(), &decoded).expect("one batch");
            let owners = positions.into_iter().collect::<Vec<_>>();
            let reference = if matches!(frame.table, ScribeTable::Calls | ScribeTable::Spans) {
                let ScribeWrite::Capture(capture) = &slice[5] else {
                    unreachable!("position 5 is the capture")
                };
                CallCapture::project(&[(5, &**capture)])
                    .expect("the capture projects")
                    .into_iter()
                    .find(|(destination, _, _)| *destination == frame.table)
                    .map(|(_, batch, _)| batch)
                    .expect("the capture fills this destination")
            } else {
                let rows = owners
                    .iter()
                    .flat_map(|&position| staged(&slice[position]))
                    .filter(|row| Arc::ptr_eq(row.schema(), frame.parts[0].schema()))
                    .map(|row| StagedRow::project(&[row]).expect("one row projects"))
                    .collect::<Vec<_>>();
                concat_batches(rows[0].schema_ref(), &rows).expect("reference rows")
            };
            let width = reference.num_columns();
            assert_eq!(
                decoded
                    .project(&(0..width).collect::<Vec<_>>())
                    .expect("table columns"),
                reference,
                "{table}"
            );
            if frame.table == ScribeTable::AuditLog {
                assert_eq!(
                    decoded.num_columns(),
                    width,
                    "audit rows carry their own pair"
                );
            } else {
                let column = |name: &str| {
                    decoded
                        .column_by_name(name)
                        .expect("attribution column")
                        .as_string::<i32>()
                        .iter()
                        .map(|value| value.expect("attributed").to_owned())
                        .collect::<Vec<_>>()
                };
                let pairs = frame
                    .owners
                    .iter()
                    .map(|(_, pair)| *pair)
                    .collect::<Vec<_>>();
                let ids = |pick: fn(&Attribution) -> PrincipalId| {
                    pairs
                        .iter()
                        .map(|pair| pick(pair).to_string())
                        .collect::<Vec<_>>()
                };
                assert_eq!(column(SUB_PRINCIPAL_ID), ids(|pair| pair.sub_principal_id));
                assert_eq!(column(ACT_PRINCIPAL_ID), ids(|pair| pair.act_principal_id));
            }
            seen.push((frame.table, owners));
        }
        assert_eq!(
            seen,
            [
                (ScribeTable::AuditLog, vec![0, 3]),
                (ScribeTable::ExecutionOutputs, vec![1, 4]),
                (ScribeTable::ExecutionInputs, vec![2]),
                (ScribeTable::Calls, vec![5]),
                (ScribeTable::Spans, vec![5]),
                (ScribeTable::Results, vec![1, 4]),
            ]
        );
    }

    /// Proves one Verifier execution's inputs record, state revisions, and
    /// result share a lane whatever the attempt or Card judged, while
    /// different executions of one tenant spread over several.
    ///
    /// # Panics
    ///
    /// Panics when an execution's writes split across lanes or executions
    /// do not spread.
    #[test]
    fn verification_items_share_execution_lanes_and_executions_spread() {
        let lanes: BTreeSet<u64> = (0..64)
            .map(|_| {
                let execution = ExecutionId::new_v7();
                let lane = ScribeSink::lane(&direct_inputs(execution, background()));
                assert_eq!(ScribeSink::lane(&execution_state(execution).0), lane);
                for _ in 0..2 {
                    let attempt = execution_result(execution, &uid(), background(), 0, 0);
                    assert_eq!(ScribeSink::lane(&attempt), lane);
                }
                lane % SCRIBE_LANES as u64
            })
            .collect();
        assert!(lanes.len() > 1, "one tenant's executions spread over lanes");
    }

    /// Proves a state revision is acknowledged once its own frame is,
    /// while another frame of its slice is still held in Scribe.
    ///
    /// # Panics
    ///
    /// Panics when the revision waits for the held frame or the slice
    /// completes before it is released.
    #[tokio::test]
    async fn a_revision_is_acknowledged_at_its_own_frame() {
        let scribe = Arc::new(TableGate::new(ScribeTable::Objects));
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let (revision, acked) = execution_state(ExecutionId::new_v7());
        let slice = vec![object("held").0, revision];
        let writing = tokio::spawn({
            let outbox = Arc::clone(&outbox);
            async move {
                outbox
                    .sink()
                    .write(tenant, uuid::Uuid::now_v7(), &slice)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), acked)
            .await
            .expect("the revision is not held by its slice")
            .expect("the revision is accepted");
        assert!(!writing.is_finished(), "the object frame is still held");
        scribe.release.add_permits(1);
        writing
            .await
            .expect("the write completes")
            .expect("the slice is written");
    }

    /// A Scribe that holds every frame naming execution `held` until
    /// `release` has a permit, reports the first held frame it admits as
    /// failed, as when its ACK is lost, and acknowledges everything through
    /// `inner`.
    struct Stalling {
        /// Records every admitted frame.
        inner: Arc<RecordingScribe>,
        /// The held execution's ID, as its rows spell it.
        held: String,
        /// Permits the held frames wait for.
        release: tokio::sync::Semaphore,
        /// Signalled when a held frame arrives and after every admission.
        progress: tokio::sync::Notify,
        /// Whether a held frame's ACK was already lost.
        lost: std::sync::atomic::AtomicBool,
    }

    impl Stalling {
        /// Holds execution `held`'s frames.
        fn new(held: ExecutionId) -> Self {
            Self {
                inner: Arc::default(),
                held: held.to_string(),
                release: tokio::sync::Semaphore::new(0),
                progress: tokio::sync::Notify::new(),
                lost: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// Waits until `done` holds of the admitted frames, rechecking after
        /// every admission or held arrival.
        ///
        /// # Panics
        ///
        /// Panics when `done` still fails ten seconds after the last signal.
        async fn until(&self, done: impl Fn(&[Received]) -> bool) {
            while !done(&self.inner.received()) {
                tokio::time::timeout(Duration::from_secs(10), self.progress.notified())
                    .await
                    .expect("the outbox makes progress");
            }
        }
    }

    #[async_trait::async_trait]
    impl Scribe for Stalling {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Admits `frame` through the recording Scribe, after a release
        /// permit when it names the held execution, losing the first held
        /// admission's ACK.
        ///
        /// # Errors
        ///
        /// Returns [`ScribeError::IngressClosed`] for the lost ACK and the
        /// recording Scribe's refusal otherwise.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let held = String::from_utf8_lossy(&payload_ipc(&frame.payload)).contains(&self.held);
            if held {
                self.progress.notify_one();
                self.release
                    .acquire()
                    .await
                    .expect("the release stays open")
                    .forget();
            }
            let admission = self.inner.ingest_frame(frame).await;
            self.progress.notify_one();
            if held && !self.lost.swap(true, Ordering::SeqCst) {
                return Err(ScribeError::IngressClosed);
            }
            admission
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }

    /// Proves independent executions drain while one execution's lane is
    /// stalled, and the stalled execution keeps its order across slices and
    /// a lost ACK: execution A's inputs record is held in Scribe while its
    /// result is staged behind it, another execution in another lane of the
    /// same tenant and an execution of another tenant are written in full
    /// meanwhile, and once released A's inputs frame, whose ACK is lost, is
    /// replayed under the same batch id before A's output and then its
    /// summary are submitted.
    ///
    /// # Panics
    ///
    /// Panics when the other executions wait for A, A's frames overtake its
    /// inputs, or the replay changes identity.
    #[tokio::test]
    async fn verification_lanes_keep_phase_order_across_retry() {
        let held = ExecutionId::new_v7();
        let lane = |execution| {
            ScribeSink::lane(&direct_inputs(execution, background())) % SCRIBE_LANES as u64
        };
        let free = std::iter::repeat_with(ExecutionId::new_v7)
            .take(64)
            .find(|execution| lane(*execution) != lane(held))
            .expect("some execution takes another lane");
        let scribe = Arc::new(Stalling::new(held));
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            BIFROST_INGEST_REQUEST_LIMIT_BYTES,
        );
        let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        let stage = |tenant, execution| {
            outbox.stage(tenant, direct_inputs(execution, background()));
            outbox.stage(
                tenant,
                execution_result(execution, &uid(), background(), 0, 0),
            );
        };
        outbox.stage(tenant, direct_inputs(held, background()));
        tokio::time::timeout(Duration::from_secs(10), scribe.progress.notified())
            .await
            .expect("A's inputs reach Scribe");
        outbox.stage(tenant, execution_result(held, &uid(), background(), 0, 0));
        stage(tenant, free);
        stage(other, ExecutionId::new_v7());

        let summaries = |frames: &[Received]| {
            frames
                .iter()
                .filter(|frame| frame.table == "bifrost.verification.results")
                .count()
        };
        scribe.until(|frames| summaries(frames) == 2).await;
        let names = |frame: &Received, execution: &str| {
            String::from_utf8_lossy(&frame.ipc).contains(execution)
        };
        assert!(
            scribe
                .inner
                .received()
                .iter()
                .all(|frame| !names(frame, &scribe.held)),
            "nothing of A is admitted while it is held"
        );

        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        settle(&outbox).await;
        let frames: Vec<_> = scribe
            .inner
            .received()
            .into_iter()
            .filter(|frame| names(frame, &scribe.held))
            .collect();
        let tables: Vec<_> = frames.iter().map(|frame| frame.table.as_str()).collect();
        assert_eq!(
            tables,
            [
                "bifrost.verification.execution_inputs",
                "bifrost.verification.execution_inputs",
                "bifrost.verification.execution_outputs",
                "bifrost.verification.results",
            ]
        );
        assert_eq!(
            frames[0].batch_id, frames[1].batch_id,
            "the replay is identical"
        );
        assert_eq!(summaries(&scribe.inner.received()), 3);
    }

    /// One completed storage object write at `path`, and the receiver its
    /// acknowledgement fires.
    fn object(path: &str) -> (ScribeWrite, tokio::sync::oneshot::Receiver<()>) {
        let recorded_at = chrono::Utc::now();
        let fact = ObjectFact {
            storage_path: path.to_owned(),
            backend: StorageBackendKind::Local,
            size_bytes: 1,
            origin: ObjectOrigin::CardFile,
            state: ObjectState::Completed,
            recorded_at,
            recorder_id: uuid::Uuid::now_v7(),
            began_at: recorded_at,
            card_uid: Some(uid()),
            relative_path: Some("a.txt".to_owned()),
            detail: ObjectDetail {
                attribution: Some(background()),
                sha256: Some(base64::engine::general_purpose::STANDARD.encode([7; 32])),
                ..ObjectDetail::default()
            },
        };
        let (acked, receiver) = tokio::sync::oneshot::channel();
        let write = ScribeWrite::from(wyrd_runtime::objects::StagedObject { fact, acked });
        (write, receiver)
    }

    /// One accepted Run operation's metric rows, each too large to share a
    /// stream under [`SMALL_REQUEST_BYTES`], and the receiver their
    /// acknowledgement fires.
    ///
    /// # Panics
    ///
    /// Panics when the rows do not form a batch.
    fn split_rows() -> (ScribeWrite, tokio::sync::oneshot::Receiver<()>) {
        let names = arrow::array::StringArray::from_iter_values(
            (0..SPLIT_STREAMS).map(|row| format!("{row}").repeat(SMALL_REQUEST_BYTES / 3)),
        );
        let rows = arrow::array::RecordBatch::try_from_iter([(
            "name",
            Arc::new(names) as arrow::array::ArrayRef,
        )])
        .expect("the rows form a batch");
        let (sender, acked) = tokio::sync::oneshot::channel();
        let write = ScribeWrite::FencedRows {
            table: ScribeTable::ExperimentMetrics,
            batch: uuid::Uuid::now_v7(),
            rows,
            attribution: background(),
            acked: Mutex::new(Some(sender)),
        };
        (write, acked)
    }

    /// Streams [`split_rows`] is submitted as: one per row.
    const SPLIT_STREAMS: usize = 4;

    /// Proves a multirow recording whose first stream Scribe acknowledged
    /// and whose second it rejected for good is never reported written: the
    /// slice completes, the remaining streams are still submitted, and the
    /// waiter's sender is dropped, an unknown outcome, never success.
    ///
    /// # Panics
    ///
    /// Panics when the waiter is told the rows were written.
    #[tokio::test]
    async fn a_split_recording_is_not_acknowledged_after_a_later_stream_is_rejected() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.accept_next();
        scribe.refuse_next(ScribeError::PayloadTooLarge {
            bytes: SMALL_REQUEST_BYTES + 1,
            limit: SMALL_REQUEST_BYTES,
        });
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            SMALL_REQUEST_BYTES,
        );
        let (write, acked) = split_rows();
        let slice = vec![write];

        outbox
            .sink()
            .write(DataTenantId::new_v7(), uuid::Uuid::now_v7(), &slice)
            .await
            .expect("a terminal rejection completes the slice");
        drop(slice);

        assert_eq!(
            scribe.attempts(),
            SPLIT_STREAMS,
            "every stream is submitted"
        );
        assert_eq!(scribe.rows(), SPLIT_STREAMS - 1);
        acked
            .await
            .expect_err("a recording missing a rejected stream is not written");
    }

    /// Proves a multirow recording whose first stream Scribe acknowledged
    /// and whose second it deferred is not acknowledged early: the slice
    /// fails for retry with the waiter still pending, and the retried slice
    /// resubmits the same identities, acknowledges the waiter once every
    /// stream is taken, and leaves each row once under its stream's identity.
    ///
    /// # Panics
    ///
    /// Panics when the waiter is notified before the retry, the retry does
    /// not notify it, or a stream changes identity.
    #[tokio::test]
    async fn a_split_recording_is_acknowledged_only_once_every_stream_is() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.accept_next();
        scribe.refuse_next(ScribeError::IngestBusy {
            table: ScribeTable::ExperimentMetrics.fqn().to_owned(),
        });
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            SMALL_REQUEST_BYTES,
        );
        let (write, mut acked) = split_rows();
        let slice = vec![write];
        let (tenant, key) = (DataTenantId::new_v7(), uuid::Uuid::now_v7());

        let refused = outbox.sink().write(tenant, key, &slice).await;
        assert_eq!(refused, Err(ScribeRefusal::Saturated));
        assert!(
            pending(&mut acked),
            "one acknowledged stream of several is not the recording"
        );
        let first = scribe.submitted();
        assert_eq!(first.len(), 2, "no stream follows a deferred one");

        outbox
            .sink()
            .write(tenant, key, &slice)
            .await
            .expect("the retried slice is written");
        acked.await.expect("every stream was acknowledged");
        let retried = scribe.submitted();
        assert_eq!(retried[2..4], first[..], "a retry keeps each identity");
        let kept = retained(scribe.received());
        assert_eq!(kept.len(), SPLIT_STREAMS);
        assert_eq!(
            kept.iter().map(|frame| frame.rows).sum::<usize>(),
            SPLIT_STREAMS
        );
    }

    /// Whether `acked` has not fired yet.
    fn pending(acked: &mut tokio::sync::oneshot::Receiver<()>) -> bool {
        matches!(
            acked.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    }

    /// Proves an inventory write's acknowledgement is its own and isolated.
    ///
    /// While an object frame is held in Scribe its waiter is not notified,
    /// so a caller's bounded wait times out, and audit, capture, a server
    /// span copy, and a direct execution's inputs and result in other lanes
    /// are written meanwhile; a lost ACK is not success, and the waiter is
    /// notified only once the replayed frame is acknowledged. A terminal
    /// rejection and a process that reaches no Scribe drop the waiter's
    /// sender instead, an unknown outcome, never success.
    ///
    /// # Panics
    ///
    /// Panics when a waiter is notified without its own acknowledgement,
    /// another producer waits for the held write, or a lost write notifies.
    #[tokio::test]
    async fn inventory_ack_is_isolated() {
        let lane = |write: &ScribeWrite| ScribeSink::lane(write) % SCRIBE_LANES as u64;
        let path = (0..64)
            .map(|index| format!("held-{index}"))
            .find(|path| lane(&object(path).0) != 0)
            .expect("some path takes a lane other than the span lane");
        let held_lane = lane(&object(&path).0);
        let elsewhere = |make: &dyn Fn() -> ScribeWrite| {
            std::iter::repeat_with(make)
                .take(256)
                .find(|write| lane(write) != held_lane)
                .expect("some write takes another lane")
        };
        let scribe = Arc::new(TableGate::new(ScribeTable::Objects));
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            BIFROST_INGEST_REQUEST_LIMIT_BYTES,
        );
        let tenant = DataTenantId::new_v7();
        let (write, mut acked) = object(&path);
        outbox.stage(tenant, write);
        tokio::time::timeout(Duration::from_secs(10), scribe.arrived.notified())
            .await
            .expect("the object frame reaches Scribe");

        outbox.stage(
            tenant,
            elsewhere(&|| decision("bifrost.record.write").into()),
        );
        outbox.stage(tenant, elsewhere(&|| capture(tenant).into()));
        let (route, span) = span_copy(tenant);
        ServerSpanSink::new(Arc::clone(&outbox)).stage(route, span);
        let execution = std::iter::repeat_with(ExecutionId::new_v7)
            .take(256)
            .find(|execution| lane(&direct_inputs(*execution, background())) != held_lane)
            .expect("some execution takes another lane");
        outbox.stage(tenant, direct_inputs(execution, background()));
        outbox.stage(
            tenant,
            execution_result(execution, &uid(), background(), 0, 0),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let tables: HashSet<_> = scribe
                .inner
                .received()
                .into_iter()
                .map(|frame| frame.table)
                .collect();
            let written = [
                "bifrost.gateway.calls",
                "bifrost.traces.spans",
                "bifrost.verification.execution_inputs",
                "bifrost.verification.results",
            ]
            .iter()
            .all(|table| tables.contains(*table));
            if written && !scribe.inner.audit_frames().is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "other producers wait: {tables:?}"
            );
            tokio::task::yield_now().await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut acked)
                .await
                .is_err(),
            "a held write's bounded wait times out"
        );

        scribe.inner.refuse_next(ScribeError::IngressClosed);
        scribe.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), scribe.arrived.notified())
            .await
            .expect("the refused frame is replayed");
        assert!(pending(&mut acked), "a lost ACK is not success");
        scribe.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), acked)
            .await
            .expect("the acknowledgement arrives")
            .expect("its own acknowledgement notifies the waiter");

        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        settle(&outbox).await;
        scribe.inner.refuse_next(ScribeError::InvalidFrame);
        let (write, rejected) = object(&path);
        outbox.stage(tenant, write);
        assert!(
            tokio::time::timeout(Duration::from_secs(10), rejected)
                .await
                .expect("the rejection settles")
                .is_err(),
            "a rejected write never notifies success"
        );

        let unreachable = ScribeSink::outbox(None, BIFROST_INGEST_REQUEST_LIMIT_BYTES);
        let (write, dropped) = object(&path);
        unreachable.stage(tenant, write);
        assert!(
            tokio::time::timeout(Duration::from_secs(10), dropped)
                .await
                .expect("the drop settles")
                .is_err(),
            "a dropped write never notifies success"
        );
    }

    /// Proves audit decisions stage through the [`AuditStage`] seam and frame
    /// like every other write: one request's decisions share a lane and one
    /// `bifrost.system.audit_log` frame under the platform audit principal with
    /// no Card scope, the reserved system owner's decisions travel in their
    /// own frame, and every frame carries a v7 content identity.
    ///
    /// # Panics
    ///
    /// Panics when the frames, their rows, or attribution differ.
    #[tokio::test]
    async fn audit_decisions_frame_under_the_platform_audit_principal() {
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let audit: &dyn AuditStage = &*outbox;
        let tenant = DataTenantId::new_v7();
        let request = RequestId::now_v7();
        audit.stage(
            tenant,
            decision_in(request.clone(), "bifrost.query.read_decision"),
        );
        audit.stage(tenant, decision_in(request, "bifrost.record.write"));
        audit.stage(DataTenantId::SYSTEM_OWNER, decision("platform.authorize"));
        settle(&outbox).await;

        let mut frames = scribe
            .audit_frames()
            .into_iter()
            .map(|frame| {
                assert_eq!(frame.table, "bifrost.system.audit_log");
                assert_eq!(frame.principal, PLATFORM_AUDIT_PRINCIPAL);
                assert!(frame.card_scope.is_empty());
                assert_eq!(frame.batch_id.get_version_num(), 7);
                (frame.tenant, frame.rows)
            })
            .collect::<Vec<_>>();
        frames.sort_unstable();
        let mut expected = vec![(tenant, 2), (DataTenantId::SYSTEM_OWNER, 1)];
        expected.sort_unstable();
        assert_eq!(frames, expected);
    }

    /// Proves frames are sized by the bytes their rows hold, not by each
    /// one-row batch's allocated capacity: a slice of many small decisions
    /// travels as one frame, so it waits for one durable acknowledgement
    /// rather than one per few hundred rows. The slice is written straight
    /// through the sink, since the outbox spreads different requests over
    /// lanes.
    ///
    /// # Panics
    ///
    /// Panics when the write fails or the slice is split into more than one
    /// frame.
    #[tokio::test]
    async fn a_slice_of_small_writes_travels_as_one_frame() {
        const DECISIONS: usize = 2_000;
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let slice: Vec<ScribeWrite> = (0..DECISIONS)
            .map(|_| decision("bifrost.record.write").into())
            .collect();
        outbox
            .sink()
            .write(tenant, uuid::Uuid::now_v7(), &slice)
            .await
            .expect("the slice is written");

        let frames: Vec<_> = scribe
            .audit_frames()
            .into_iter()
            .map(|frame| frame.rows)
            .collect();
        assert_eq!(frames, vec![DECISIONS]);
    }

    /// Proves a retryable refusal replays the identical slice: the call and
    /// span frames are in flight together, so when the call frame is refused
    /// both are resubmitted under their original batch ids, and Scribe ends
    /// up holding each frame once.
    ///
    /// # Panics
    ///
    /// Panics when a resubmission changes identity or a frame is missing.
    #[tokio::test]
    async fn a_retry_resubmits_identical_frames() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::IngestBusy {
            table: "bifrost.gateway.calls".to_owned(),
        });
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, capture(tenant));
        settle(&outbox).await;

        let submitted = scribe.submitted();
        assert_eq!(submitted.len(), 4, "the whole slice is submitted twice");
        // The two frames are in flight together, so each attempt submits
        // them in whichever order their encodings finish.
        let (mut first, mut retry) = (submitted[..2].to_vec(), submitted[2..].to_vec());
        first.sort_unstable();
        retry.sort_unstable();
        assert_eq!(first, retry, "the retry keeps every identity");
        let held = retained(scribe.received())
            .iter()
            .map(|frame| frame.batch_id)
            .collect::<HashSet<_>>();
        assert_eq!(held, submitted[..2].iter().copied().collect::<HashSet<_>>());
    }

    /// Proves status rows of several executions travel as one ordinary
    /// shared execution-events frame, each row keeping its own attribution
    /// and its status, sequence 0, and occurrence time, and that a refused
    /// attempt and a redelivery resubmit the identical frame under one batch
    /// id with the same event identities.
    ///
    /// # Panics
    ///
    /// Panics when the rows split across frames, lose their attribution, or
    /// change on resubmission.
    #[tokio::test]
    async fn status_rows_share_one_frame_and_keep_identity_on_retry() {
        use wyrd_spec::verification::VerificationExecutionStatus as Status;
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::IngestBusy {
            table: ScribeTable::ExecutionEvents.fqn().to_owned(),
        });
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let callers = [background(), background(), background()];
        let statuses = [Status::Running, Status::Waiting, Status::Cancelled];
        let at = Utc::now();
        let slice: Vec<ScribeWrite> = callers
            .iter()
            .zip(statuses)
            .map(|(caller, status)| {
                ScribeWrite::status(
                    ExecutionId::new_v7(),
                    &uid(),
                    &uid(),
                    status,
                    None,
                    *caller,
                    at,
                )
            })
            .collect();
        let key = uuid::Uuid::now_v7();
        assert!(
            outbox.sink().write(tenant, key, &slice).await.is_err(),
            "the refused attempt fails the slice"
        );
        for _ in 0..2 {
            outbox
                .sink()
                .write(tenant, key, &slice)
                .await
                .expect("the retry is written");
        }

        let submitted = scribe.submitted();
        assert_eq!(submitted.len(), 3, "one frame per attempt");
        assert!(submitted.iter().all(|batch| *batch == submitted[0]));
        let received = scribe.received();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].ipc, received[1].ipc, "the rows are unchanged");
        let frame = &received[0];
        assert_eq!(frame.table, ScribeTable::ExecutionEvents.fqn());
        assert_eq!(frame.rows, 3);
        assert_eq!(frame.pairs, callers);
        let batch = StreamReader::try_new(std::io::Cursor::new(frame.ipc.clone()), None)
            .expect("the frame opens")
            .next()
            .expect("the frame has a batch")
            .expect("the batch decodes");
        let text = |name: &str| -> Vec<Option<String>> {
            let column = arrow::compute::cast(
                batch.column_by_name(name).expect("the column is present"),
                &arrow::datatypes::DataType::Utf8,
            )
            .expect("the column casts");
            column
                .as_string::<i32>()
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect()
        };
        assert_eq!(text("event"), vec![Some("status".to_owned()); 3]);
        assert_eq!(
            text("status"),
            ["running", "waiting", "cancelled"].map(|word| Some(word.to_owned()))
        );
        assert_eq!(text("sequence"), vec![Some("0".to_owned()); 3]);
        assert_eq!(text("reason"), vec![None; 3]);
        assert_eq!(
            batch.column_by_name("value").expect("value").null_count(),
            3
        );
        let micros = batch
            .column_by_name("occurred_at")
            .expect("occurred_at")
            .as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
            .values()
            .to_vec();
        assert_eq!(micros, vec![at.timestamp_micros(); 3]);
        let ids = text("event_id");
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3);
    }

    /// Proves a queued result keeps its write identities however it is
    /// staged: written in three slices, alongside or after other results and
    /// in either order, its output and its summary are each their own
    /// one-row frame under one batch id per table, carrying the same
    /// encoded rows every time, the two tables' ids differ, and other
    /// results keep their own ids. Five result writes cost ten frames.
    ///
    /// # Panics
    ///
    /// Panics when a resubmission changes a result's identity or rows, two
    /// results or tables share an identity, or a frame holds another row.
    #[tokio::test]
    async fn result_redelivery_keeps_batch_identity() {
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let attribution = background();
        let [selected, other, later] = [(); 3].map(|()| result(&uid(), attribution));
        let slices = [
            vec![awaited(copied(&selected)), awaited(other)],
            vec![awaited(later), awaited(copied(&selected))],
            vec![awaited(selected)],
        ];
        for slice in &slices {
            outbox
                .sink()
                .write(tenant, uuid::Uuid::now_v7(), slice)
                .await
                .expect("the slice is written");
        }

        let received = scribe.received();
        assert_eq!(received.len(), 10, "two one-row frames per result write");
        let mut identities = HashMap::<(String, String), HashSet<_>>::new();
        for frame in &received {
            let [result_id] = frame_results(frame).try_into().expect("one row per frame");
            identities
                .entry((frame.table.clone(), result_id))
                .or_default()
                .insert((frame.batch_id, frame.ipc.clone()));
        }
        assert_eq!(identities.len(), 6, "three results in two tables");
        assert!(
            identities.values().all(|written| written.len() == 1),
            "every write of a result carries one identity and its rows: {identities:?}"
        );
        let ids = identities
            .values()
            .flatten()
            .map(|(batch_id, _)| *batch_id)
            .collect::<HashSet<_>>();
        assert_eq!(ids.len(), 6, "no two results or tables share an identity");
    }

    /// Proves direct results deliver as destination batches beside a queued
    /// one: a slice of 64 direct executions' inputs and results and one
    /// queued result is one inputs frame, one output frame, and one summary
    /// frame of 64 rows each plus the queued result's two keyed one-row
    /// frames, every summary frame after every detail frame. When Scribe
    /// refuses a frame retryably, writing the slice again under its key
    /// resubmits every frame under its original batch id and Scribe holds
    /// every row once.
    ///
    /// # Panics
    ///
    /// Panics when direct rows split into more frames, a summary precedes a
    /// detail, the retry changes an identity, or a row is missing.
    #[tokio::test]
    async fn direct_results_deliver_as_destination_batches() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::IngestBusy {
            table: "bifrost.verification.execution_inputs".to_owned(),
        });
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let mut slice = Vec::new();
        for _ in 0..64 {
            let attribution = background();
            slice.push(direct_inputs(ExecutionId::new_v7(), attribution));
            slice.push(result(&uid(), attribution));
        }
        slice.push(awaited(result(&uid(), background())));
        let key = uuid::Uuid::now_v7();
        outbox
            .sink()
            .write(tenant, key, &slice)
            .await
            .expect_err("Scribe refuses the first attempt");
        outbox
            .sink()
            .write(tenant, key, &slice)
            .await
            .expect("the retried slice is written");

        let received = retained(scribe.received());
        let mut shape = received
            .iter()
            .map(|frame| (frame.table.as_str(), frame.rows))
            .collect::<Vec<_>>();
        shape.sort_unstable();
        assert_eq!(
            shape,
            [
                ("bifrost.verification.execution_inputs", 64),
                ("bifrost.verification.execution_outputs", 1),
                ("bifrost.verification.execution_outputs", 64),
                ("bifrost.verification.results", 1),
                ("bifrost.verification.results", 64),
            ]
        );
        let submitted = scribe.submitted();
        let (first, retry) = submitted.split_at(submitted.len() - 5);
        assert!(!first.is_empty(), "the refused attempt submitted frames");
        assert!(
            first.iter().all(|id| retry.contains(id)),
            "the retry keeps every identity"
        );
        let tables = retry
            .iter()
            .map(|id| {
                received
                    .iter()
                    .find(|frame| frame.batch_id == *id)
                    .map(|frame| frame.table.as_str())
                    .expect("every submitted frame is held")
            })
            .collect::<Vec<_>>();
        let summaries = tables
            .iter()
            .position(|table| *table == "bifrost.verification.results")
            .expect("summaries are submitted");
        assert!(
            tables[summaries..]
                .iter()
                .all(|table| *table == "bifrost.verification.results"),
            "every summary follows every detail: {tables:?}"
        );
    }

    /// Proves a terminal refusal is consumed: the rejected frame is dropped,
    /// the slice's other frames are still written, and a later write for the
    /// tenant is not blocked behind it.
    ///
    /// # Panics
    ///
    /// Panics when the rejection blocks or retries any write.
    #[tokio::test]
    async fn a_terminal_rejection_never_blocks_later_writes() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::InvalidFrame);
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, capture(tenant));
        settle(&outbox).await;
        outbox.stage(tenant, capture(tenant));
        settle(&outbox).await;

        // Either capture frame may arrive first and take the refusal, so the
        // first slice leaves one frame and the second writes both.
        let mut tables = scribe
            .received()
            .iter()
            .map(|frame| frame.table.clone())
            .collect::<Vec<_>>();
        assert_eq!(tables.len(), 3, "{tables:?}");
        tables[1..].sort_unstable();
        assert_eq!(
            tables[1..],
            ["bifrost.gateway.calls", "bifrost.traces.spans"]
        );
        assert_eq!(scribe.attempts(), 4, "the rejected frame is never retried");
    }

    /// Proves a process that reaches no Scribe consumes its writes.
    ///
    /// # Panics
    ///
    /// Panics when the outbox claims a route or does not settle.
    #[tokio::test]
    async fn an_unreachable_route_drops() {
        let outbox = ScribeSink::outbox(None, BIFROST_INGEST_REQUEST_LIMIT_BYTES);
        assert!(!outbox.sink().reaches_scribe());
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, capture(tenant));
        settle(&outbox).await;
    }

    /// Proves a pod without a local Scribe routes over the peer plane from
    /// membership and its peer identity alone, with no Oracle runtime, and
    /// keeps writes pending while membership names no ready Scribe.
    ///
    /// # Panics
    ///
    /// Panics when no peer route is selected or a write settles without a
    /// Scribe to take it.
    #[tokio::test]
    async fn a_peer_route_needs_no_oracle() {
        let outbox = outage_outbox();
        assert!(outbox.sink().reaches_scribe());
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, capture(tenant));
        let soon = Instant::now() + Duration::from_millis(200);
        assert_eq!(
            outbox.settle(soon).await,
            1,
            "a write waits for a ready Scribe"
        );
    }

    /// An outbox routed over the peer plane while membership names no ready
    /// Scribe: a sustained outage in which every write stays pending.
    ///
    /// # Panics
    ///
    /// Panics when no peer route is selected.
    fn outage_outbox() -> Arc<ScribeOutbox> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused.invalid/none")
            .expect("lazy pool builds without connecting");
        let cluster = Arc::new(ClusterRegistry::new(
            vala_sql::postgres::ValaPostgres::from_pool(pool),
            NodeId::new(uuid::Uuid::now_v7()),
        ));
        let tls = BifrostPeerTls::new(
            Vec::new(),
            "bifrost-peer".to_owned(),
            Vec::new(),
            secrecy::SecretString::from(String::new()),
        );
        let route = ScribeRoute::select(None, &cluster, Some(&tls), None);
        assert!(matches!(route, Some(ScribeRoute::Peer(_))));
        ScribeSink::outbox(route, BIFROST_INGEST_REQUEST_LIMIT_BYTES)
    }

    /// One tenant span copy routed to `tenant`, and the span it carries.
    ///
    /// # Panics
    ///
    /// Panics when the fixed principal id does not parse.
    fn span_copy(tenant: DataTenantId) -> (TenantSpanRoute, ResourceSpans) {
        let span = Span {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            name: "request".to_owned(),
            start_time_unix_nano: 1,
            end_time_unix_nano: 2,
            ..Span::default()
        };
        (
            TenantSpanRoute {
                tenant,
                attribution: Attribution::direct(
                    "01900000-0000-7000-8000-000000000007"
                        .parse()
                        .expect("a principal id"),
                ),
            },
            ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..ScopeSpans::default()
                }],
                ..ResourceSpans::default()
            },
        )
    }

    /// Waits for every one of `spans`' permits to be free again.
    ///
    /// A written copy's permit is released when the outbox frees the copy on
    /// the blocking pool, and a cancelled write's when its task is dropped;
    /// both can land after `settle` or `shutdown` returns, so this acquires
    /// the whole pool rather than reading its count.
    ///
    /// # Panics
    ///
    /// Panics when a permit is still held after ten seconds.
    async fn every_permit_returns(spans: &ServerSpanSink) {
        let all = u32::try_from(TENANT_SPAN_PERMITS).expect("the permit pool fits a u32");
        let permits =
            tokio::time::timeout(Duration::from_secs(10), spans.permits().acquire_many(all))
                .await
                .expect("every permit returns")
                .expect("the permit pool stays open");
        drop(permits);
    }

    /// Proves platform diagnostics have their own bounded pool: through a
    /// sustained Scribe outage diagnostics past it, and any record over the
    /// Proves tenant span staging is capped through a sustained Scribe
    /// outage without starving sibling writes: copies beyond the permit pool
    /// are dropped at once, audit and capture writes still stage, and
    /// abandoning the outbox at shutdown returns every permit. A copy
    /// written once Scribe answers returns its permit too.
    ///
    /// # Panics
    ///
    /// Panics when staging exceeds the cap, a sibling write is refused, or a
    /// permit is not returned.
    #[tokio::test]
    async fn sustained_scribe_outage_caps_tenant_spans() {
        let outbox = outage_outbox();
        let spans = ServerSpanSink::new(Arc::clone(&outbox));
        let tenant = DataTenantId::new_v7();
        for _ in 0..TENANT_SPAN_PERMITS + 16 {
            let (route, copy) = span_copy(tenant);
            spans.stage(route, copy);
        }
        assert_eq!(outbox.pending(), TENANT_SPAN_PERMITS, "the cap holds");
        assert_eq!(spans.permits().available_permits(), 0);
        outbox.stage(tenant, decision("cards.read"));
        outbox.stage(tenant, capture(tenant));
        assert_eq!(
            outbox.pending(),
            TENANT_SPAN_PERMITS + 2,
            "audit and capture take no span permit"
        );
        assert_eq!(
            outbox.shutdown(Instant::now()).await,
            TENANT_SPAN_PERMITS + 2
        );
        every_permit_returns(&spans).await;

        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let spans = ServerSpanSink::new(Arc::clone(&outbox));
        let (route, copy) = span_copy(tenant);
        spans.stage(route, copy);
        settle(&outbox).await;
        let received = scribe.received();
        assert_eq!(received.len(), 1, "{received:?}");
        assert_eq!(received[0].table, "bifrost.traces.spans");
        assert_eq!(received[0].pairs, [route.attribution]);
        every_permit_returns(&spans).await;
    }

    /// A Scribe request ceiling well below the default, so a modest set of
    /// verification outputs needs several frames.
    const SMALL_REQUEST_BYTES: usize = 64 * 1024;

    /// Judgments whose output rows together split into several frames under
    /// [`SMALL_REQUEST_BYTES`] while each row fits.
    const DETAIL_RESULTS: usize = 8;

    /// Reason length of each [`detail`] judgment's one requirement.
    const DETAIL_REASON_BYTES: usize = 4096;

    /// [`DETAIL_RESULTS`] judgments attributed to `attribution`, whose
    /// output rows split into several frames under [`SMALL_REQUEST_BYTES`].
    /// They are attempts of `execution`, so they share one lane and are
    /// written as one slice.
    fn detail(attribution: Attribution, execution: ExecutionId) -> Vec<ScribeWrite> {
        (0..DETAIL_RESULTS)
            .map(|_| execution_result(execution, &uid(), attribution, 1, DETAIL_REASON_BYTES))
            .collect()
    }

    /// Starts an outbox submitting along `route` under a `request_bytes`
    /// Scribe ceiling.
    fn route_outbox(route: ScribeRoute, request_bytes: usize) -> Arc<ScribeOutbox> {
        ScribeSink::bounded_outbox(
            Some(route),
            request_bytes,
            ScribeSink::DEFAULT_LIMITS,
            None,
            None,
        )
    }

    /// Each distinct acknowledged frame once, in first-acknowledged order,
    /// as Scribe's batch-id dedup would retain them.
    fn retained(received: Vec<Received>) -> Vec<Received> {
        let mut seen = HashSet::new();
        received
            .into_iter()
            .filter(|frame| seen.insert(frame.batch_id))
            .collect()
    }

    /// The result ID of every output row in `frames`, in order.
    ///
    /// # Panics
    ///
    /// Panics when an item frame does not decode.
    fn output_results(frames: &[Received]) -> Vec<String> {
        frames
            .iter()
            .filter(|frame| frame.table == "bifrost.verification.execution_outputs")
            .flat_map(frame_results)
            .collect()
    }

    /// The result ID of every row of the Verifier result `frame`, in order.
    ///
    /// # Panics
    ///
    /// Panics when the frame does not decode.
    fn frame_results(frame: &Received) -> Vec<String> {
        StreamReader::try_new(std::io::Cursor::new(frame.ipc.clone()), None)
            .expect("a result frame opens")
            .flat_map(|batch| {
                let batch = batch.expect("a result batch decodes");
                let ids = batch
                    .column_by_name("result_id")
                    .expect("result_id column")
                    .as_string::<i32>()
                    .clone();
                (0..ids.len())
                    .map(|row| ids.value(row).to_owned())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Asserts `frames` carry `results` output rows, each result once, in
    /// more than one frame within the small ceiling's budget, and that every
    /// output frame precedes every summary frame. Output frames are in flight
    /// together, so rows are compared without order.
    ///
    /// # Panics
    ///
    /// Panics when a row is missing or repeated, a frame is over budget, or
    /// a summary precedes an output.
    fn assert_bounded_detail(frames: &[Received], results: usize) {
        let tables = frames
            .iter()
            .map(|frame| frame.table.as_str())
            .collect::<Vec<_>>();
        let split = tables
            .iter()
            .position(|table| *table == "bifrost.verification.results")
            .expect("summaries were written");
        let (items, summaries) = tables.split_at(split);
        assert!(
            summaries
                .iter()
                .all(|table| *table == "bifrost.verification.results"),
            "every summary follows every output: {tables:?}"
        );
        assert!(
            items.len() > 1
                && items
                    .iter()
                    .all(|table| *table == "bifrost.verification.execution_outputs"),
            "the outputs split into several frames before the summaries: {tables:?}"
        );
        assert!(
            frames
                .iter()
                .all(|frame| frame.ipc.len() <= SMALL_REQUEST_BYTES),
            "every frame fits the Scribe request ceiling: {:?}",
            frames
                .iter()
                .map(|frame| (frame.table.as_str(), frame.ipc.len()))
                .collect::<Vec<_>>()
        );
        let rows = output_results(frames);
        assert_eq!(rows.len(), results, "every output row once");
        assert_eq!(
            rows.iter().collect::<HashSet<_>>().len(),
            results,
            "no output row repeats"
        );
    }

    /// A Scribe that acknowledges through `inner` but reports the
    /// `lose`-th submission (zero-based) as failed, as when its ACK is lost.
    struct LostAck {
        /// Records every acknowledged frame.
        inner: Arc<RecordingScribe>,
        /// Submission whose ACK is lost.
        lose: usize,
        /// Submissions so far.
        seen: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Scribe for LostAck {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Acknowledges `frame` through the recording Scribe, then reports
        /// the scripted submission as unavailable.
        ///
        /// # Errors
        ///
        /// Returns [`ScribeError::IngressClosed`] for the lost submission and
        /// the recording Scribe's refusal otherwise.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let admission = self.inner.ingest_frame(frame).await?;
            if self.seen.fetch_add(1, Ordering::Relaxed) == self.lose {
                return Err(ScribeError::IngressClosed);
            }
            Ok(admission)
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }

    /// Proves gateway captures larger than one frame are grouped before they
    /// are projected: skewed payload captures, metadata-only captures, a
    /// two-attempt call and many owners reach in-process frames within the
    /// budget, each its own batch built by one payload concatenation and
    /// never copied again by a split, except one oversized capture that
    /// travels alone; the frames read back every row once in slice order
    /// with its own owner, and a retry or the peer plane yields the same
    /// frame ids and rows.
    ///
    /// # Panics
    ///
    /// Panics when a frame is over budget or undercharged, a row is lost,
    /// repeated, reordered or misattributed, the frames copy the payloads
    /// more than once, or a retry or the peer plane changes a frame.
    #[test]
    fn large_captures_reach_bounded_frames_without_a_split_copy() {
        use wyrd_dev_fixtures::alloc::CountingAllocator;
        let tenant = DataTenantId::new_v7();
        let budget = 256 * 1024;
        let both = [GatewayPayloadField::Request, GatewayPayloadField::Response];
        let sizes = [
            90_000, 10_000, 150_000, 0, 20_000, 700_000, 0, 60_000, 5_000, 120_000,
        ];
        let slice = sizes
            .iter()
            .enumerate()
            .map(|(index, &bytes)| {
                let mut facts = if bytes == 0 {
                    facts(policy(GatewayCaptureMode::Metadata, &[]))
                } else {
                    facts(policy(GatewayCaptureMode::Payload, &both))
                };
                facts.tenant = tenant;
                if bytes > 0 {
                    facts.request = Some(serde_json::json!({
                        "model": "dep-a/a",
                        "messages": [{"role": "user", "content": "x".repeat(bytes)}],
                    }));
                }
                if index == 2 {
                    let mut retried = facts.attempts[0].clone();
                    retried.ordinal = std::num::NonZeroU32::new(2).expect("nonzero");
                    facts.attempts.push(retried);
                    facts.attempts[0].outcome = facts.outcome;
                }
                ScribeWrite::from(call_capture_from_facts(facts).expect("the capture projects"))
            })
            .collect::<Vec<_>>();
        let captures = slice
            .iter()
            .enumerate()
            .map(|(index, write)| match write {
                ScribeWrite::Capture(capture) => (index, &**capture),
                _ => unreachable!("every write is a capture"),
            })
            .collect::<Vec<_>>();
        let content = captures
            .iter()
            .map(|(_, capture)| capture.content_bytes())
            .sum::<usize>();
        let reference = CallCapture::project(&captures).expect("the slice projects");

        let key = uuid::Uuid::now_v7();
        let deliver = |in_process| {
            let mut lost = BTreeSet::new();
            let frames = ScribeSink::frames(&slice, budget, &mut lost);
            assert!(lost.is_empty());
            let mut delivered = Vec::new();
            for (index, frame) in frames.iter().enumerate() {
                for (place, chunk) in ScribeSink::chunks(frame, budget).iter().enumerate() {
                    let streams = chunk
                        .encode(tenant, (key, index, place), budget, in_process)
                        .expect("the chunk encodes");
                    delivered.extend(
                        streams
                            .into_iter()
                            .map(|(batch, owners)| (frame.table, batch, owners)),
                    );
                }
            }
            delivered
        };
        let (local, allocated) = CountingAllocator::measure(|| deliver(true));
        assert!(
            allocated < content + content / 2,
            "the payloads are copied once: {allocated} bytes for {content}"
        );
        let decoded = |payload: &FramePayload| match payload {
            FramePayload::Rows { rows, .. } => rows.clone(),
            FramePayload::Ipc(ipc) => {
                let batches = StreamReader::try_new(std::io::Cursor::new(ipc.to_vec()), None)
                    .expect("the stream opens")
                    .map(|batch| batch.expect("the stream decodes"))
                    .collect::<Vec<_>>();
                concat_batches(batches[0].schema_ref(), &batches).expect("one batch")
            }
        };
        for (_, batch, _) in &local {
            let FramePayload::Rows { rows, wire_bytes } = &batch.payload else {
                panic!("a local frame carries its rows");
            };
            assert!(
                *wire_bytes <= budget || rows.num_rows() == 1,
                "{wire_bytes} bytes in {} rows",
                rows.num_rows()
            );
            let retained = wyrd_queue::retained_bytes(rows).expect("retained bytes");
            assert!(
                retained <= *wire_bytes + *wire_bytes / 4 + 4096,
                "a frame owns its rows: {retained} retained for {wire_bytes}"
            );
        }
        for (table, batch, owners) in reference {
            let frames = local
                .iter()
                .filter(|(destination, _, _)| *destination == table)
                .collect::<Vec<_>>();
            let width = batch.num_columns();
            let rows = frames
                .iter()
                .map(|(_, frame, _)| {
                    decoded(&frame.payload)
                        .project(&(0..width).collect::<Vec<_>>())
                        .expect("table columns")
                })
                .collect::<Vec<_>>();
            assert_eq!(
                concat_batches(batch.schema_ref(), &rows).expect("frame rows"),
                batch,
                "{}",
                table.fqn()
            );
            let subjects = frames
                .iter()
                .flat_map(|(_, frame, _)| {
                    let rows = decoded(&frame.payload);
                    rows.column_by_name(SUB_PRINCIPAL_ID)
                        .expect("subject column")
                        .as_string::<i32>()
                        .iter()
                        .map(|value| value.expect("attributed").to_owned())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                subjects,
                owners
                    .iter()
                    .map(|(_, pair)| pair.sub_principal_id.to_string())
                    .collect::<Vec<_>>()
            );
            let positions = frames
                .iter()
                .flat_map(|(_, _, positions)| positions.iter().copied())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                positions,
                owners.iter().map(|(position, _)| *position).collect()
            );
        }
        let ids = |frames: &[(ScribeTable, ScribeBatch, BTreeSet<usize>)]| {
            frames
                .iter()
                .map(|(_, batch, owners)| (batch.batch_id, owners.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&deliver(true)),
            ids(&local),
            "a retry frames identically"
        );
        let peer = deliver(false);
        assert_eq!(ids(&peer), ids(&local), "the peer plane frames identically");
        for ((_, ours, _), (_, theirs, _)) in local.iter().zip(&peer) {
            assert_eq!(decoded(&ours.payload), decoded(&theirs.payload));
        }
    }

    /// Proves verification outputs larger than one frame under a lowered
    /// Scribe ceiling reach the local Scribe as bounded frames carrying
    /// every row once before the summaries, and that after a lost
    /// ACK the identical slice resubmits identical frame ids.
    ///
    /// # Panics
    ///
    /// Panics when a frame is over budget, a row is lost or repeated, or the
    /// retry changes a frame's identity.
    #[tokio::test]
    async fn an_oversized_detail_reaches_scribe_in_bounded_frames_that_replay_identically() {
        let recording = Arc::new(RecordingScribe::default());
        let scribe = LostAck {
            inner: Arc::clone(&recording),
            lose: 1,
            seen: AtomicUsize::new(0),
        };
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::new(scribe), None),
            SMALL_REQUEST_BYTES,
        );
        let tenant = DataTenantId::new_v7();
        for write in detail(background(), ExecutionId::new_v7()) {
            outbox.stage(tenant, write);
        }
        settle(&outbox).await;

        let submitted = recording.submitted();
        let frames = retained(recording.received());
        assert!(
            submitted.len() > frames.len(),
            "the lost ACK is retried: {submitted:?}"
        );
        assert_eq!(
            submitted.iter().collect::<HashSet<_>>(),
            frames
                .iter()
                .map(|frame| &frame.batch_id)
                .collect::<HashSet<_>>(),
            "the retry resubmits only identical frame ids"
        );
        assert_bounded_detail(&frames, DETAIL_RESULTS);
    }

    /// Verifier result `write` awaited as a queued runner awaits its
    /// delivery, which keys its frames by its result.
    ///
    /// # Panics
    ///
    /// Panics when `write` is not a Verifier result.
    fn awaited(write: ScribeWrite) -> ScribeWrite {
        let ScribeWrite::Result {
            payload,
            attribution,
            ..
        } = write
        else {
            panic!("not a Verifier result");
        };
        let (sender, _) = tokio::sync::oneshot::channel();
        ScribeWrite::Result {
            payload,
            attribution,
            acked: Mutex::new(Some(sender)),
        }
    }

    /// A copy of the Verifier `write`, sharing its staged rows.
    ///
    /// # Panics
    ///
    /// Panics when `write` is not an unqueued Verifier write.
    fn copied(write: &ScribeWrite) -> ScribeWrite {
        match write {
            ScribeWrite::Result {
                payload,
                attribution,
                ..
            } => ScribeWrite::Result {
                payload: payload.clone(),
                attribution: *attribution,
                acked: Mutex::new(None),
            },
            ScribeWrite::ExecutionInputs {
                row,
                attribution,
                queued: None,
            } => ScribeWrite::ExecutionInputs {
                row: row.clone(),
                attribution: *attribution,
                queued: None,
            },
            _ => panic!("not an unqueued Verifier write"),
        }
    }

    /// Proves the pod's own Scribe and a peer Scribe receive the same
    /// prepared frames: an execution's inputs record, then in a separate
    /// slice its oversized outputs and summaries, each lose one ACK and
    /// replay under the frame ids they first carried, and both routes retain
    /// the same frames, each carrying the same rows, attribution, and encoded
    /// stream within the budget, every
    /// local frame as canonical batches Scribe never decodes and every peer
    /// frame as the IPC stream its receiver validates. A gateway capture
    /// staged alongside travels each route the same way.
    ///
    /// # Panics
    ///
    /// Panics when a route loses, repeats, or changes a frame, a local frame
    /// carries a stream, or a peer frame carries canonical rows.
    #[tokio::test]
    async fn local_canonical_and_peer_ipc_preserve_frames_and_replay() {
        let (attribution, execution) = (background(), ExecutionId::new_v7());
        let inputs = direct_inputs(execution, attribution);
        let results = detail(attribution, execution);
        let lost_ack = |inner: &Arc<RecordingScribe>| LostAck {
            inner: Arc::clone(inner),
            lose: 1,
            seen: AtomicUsize::new(0),
        };

        let local = Arc::new(RecordingScribe::default());
        let ca = BifrostPeerCa::generate("scribe.peer.test").expect("peer CA");
        let leaf = ca.issue_leaf("scribe").expect("peer leaf");
        let peer = Arc::new(RecordingScribe::default());
        let address = serve_peer(
            &ca,
            &leaf,
            ScribeCapturePeerGrpc::new(Arc::new(lost_ack(&peer)) as _, None).into_server(),
        )
        .await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused.invalid/unused")
            .expect("a lazy pool never connects");
        let cluster = ClusterRegistry::new(
            vala_sql::postgres::ValaPostgres::from_pool(pool),
            NodeId::new(uuid::Uuid::now_v7()),
        );
        cluster.publish_snapshot_for_test(ClusterSnapshot::new(vec![scribe_lease(1, address)]));
        let peers = ScribePeers {
            cluster: Arc::new(cluster),
            tls: BifrostPeerTls::new(
                ca.ca_certificate_pem().as_bytes().to_vec(),
                ca.server_name().to_owned(),
                leaf.certificate_pem().as_bytes().to_vec(),
                secrecy::SecretString::from(leaf.private_key_pem().to_owned()),
            ),
            channels: Mutex::new(HashMap::new()),
            timeout: PEER_SUBMIT_TIMEOUT,
        };

        let tenant = DataTenantId::new_v7();
        let mut routes = Vec::new();
        for (route, recording) in [
            (ScribeRoute::Local(Arc::new(lost_ack(&local)), None), &local),
            (ScribeRoute::Peer(peers), &peer),
        ] {
            let in_process = route.in_process();
            let outbox = route_outbox(route, SMALL_REQUEST_BYTES);
            outbox.stage(tenant, copied(&inputs));
            outbox.stage(tenant, capture(tenant));
            settle(&outbox).await;
            for write in &results {
                outbox.stage(tenant, copied(write));
            }
            settle(&outbox).await;

            let submitted = recording.submitted();
            let frames = retained(recording.received());
            assert!(submitted.len() > frames.len(), "a lost ACK replays");
            assert!(
                frames.iter().all(|frame| frame.canonical == in_process),
                "local frames carry rows, peer frames streams"
            );
            let (captured, judged): (Vec<_>, Vec<_>) = frames
                .into_iter()
                .partition(|frame| !frame.table.starts_with("bifrost.verification."));
            let mut captured = captured
                .iter()
                .map(|frame| (frame.table.clone(), frame.rows, frame.pairs.clone()))
                .collect::<Vec<_>>();
            captured.sort_unstable_by(|ours, theirs| ours.0.cmp(&theirs.0));
            assert_eq!(captured.len(), 2, "{captured:?}");
            let (inputs_frames, detail): (Vec<_>, Vec<_>) = judged
                .into_iter()
                .partition(|frame| frame.table == "bifrost.verification.execution_inputs");
            assert_eq!(inputs_frames.len(), 1);
            assert_bounded_detail(&detail, DETAIL_RESULTS);
            let mut frames = inputs_frames
                .into_iter()
                .chain(detail)
                .map(|frame| {
                    assert!(frame.pairs.iter().all(|pair| *pair == attribution));
                    (frame.table, frame.rows, frame.ipc)
                })
                .collect::<Vec<_>>();
            frames.sort_unstable();
            routes.push((
                frames,
                captured
                    .into_iter()
                    .map(|(table, rows, _)| (table, rows))
                    .collect::<Vec<_>>(),
            ));
        }
        let [(local_frames, local_captured), (peer_frames, peer_captured)] =
            <[_; 2]>::try_from(routes).expect("two routes");
        assert_eq!(
            local_frames, peer_frames,
            "both routes admit the same frames"
        );
        assert_eq!(local_captured, peer_captured);
    }

    /// A Scribe that acknowledges through `inner` after yielding, recording
    /// the most submissions it held at once.
    #[derive(Default)]
    struct Overlapping {
        /// Records every acknowledged frame.
        inner: Arc<RecordingScribe>,
        /// Submissions currently held.
        active: AtomicUsize,
        /// Most submissions held at once.
        peak: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Scribe for Overlapping {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Holds `frame` across a few scheduler yields, so submissions the
        /// sink keeps in flight overlap here, then acknowledges it through
        /// the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's refusal.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.inner.ingest_frame(frame).await
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }

    /// A Scribe that holds every submission until `release` is set, counting
    /// the submissions it holds per tenant and in all, and their peaks.
    struct HeldAcks {
        /// Records every acknowledged frame.
        inner: Arc<RecordingScribe>,
        /// Submissions held now, per tenant.
        held: Mutex<HashMap<DataTenantId, usize>>,
        /// Most submissions held at once in all, and per tenant.
        peaks: Mutex<(usize, HashMap<DataTenantId, usize>)>,
        /// Submissions held now in all, watched by the test.
        holding: tokio::sync::watch::Sender<usize>,
        /// Set to let every held submission be acknowledged.
        release: tokio::sync::watch::Sender<bool>,
    }

    impl HeldAcks {
        /// A Scribe holding every submission until released.
        fn new() -> Self {
            Self {
                inner: Arc::default(),
                held: Mutex::default(),
                peaks: Mutex::default(),
                holding: tokio::sync::watch::channel(0).0,
                release: tokio::sync::watch::channel(false).0,
            }
        }

        /// Submissions of `tenant` held now.
        ///
        /// # Panics
        ///
        /// Panics when the lock is poisoned.
        fn held(&self, tenant: DataTenantId) -> usize {
            self.held
                .lock()
                .expect("held")
                .get(&tenant)
                .copied()
                .unwrap_or_default()
        }

        /// Adds `delta` to `tenant`'s held count, updating the total and the
        /// peaks.
        ///
        /// # Panics
        ///
        /// Panics when a lock is poisoned.
        fn shift(&self, tenant: DataTenantId, delta: isize) {
            let mut held = self.held.lock().expect("held");
            let count = held.entry(tenant).or_default();
            *count = count.saturating_add_signed(delta);
            let count = *count;
            let total = held.values().sum::<usize>();
            drop(held);
            let mut peaks = self.peaks.lock().expect("peaks");
            peaks.0 = peaks.0.max(total);
            let peak = peaks.1.entry(tenant).or_default();
            *peak = (*peak).max(count);
            drop(peaks);
            self.holding.send_replace(total);
        }
    }

    #[async_trait::async_trait]
    impl Scribe for HeldAcks {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Holds `frame` until released, then acknowledges it through the
        /// recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's refusal.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let tenant = frame.authenticated_tenant;
            self.shift(tenant, 1);
            let _ = self
                .release
                .subscribe()
                .wait_for(|released| *released)
                .await;
            self.shift(tenant, -1);
            self.inner.ingest_frame(frame).await
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }

    /// Detail writes of one execution enough for more chunks than one writer
    /// may hold under [`SMALL_REQUEST_BYTES`].
    fn many_details() -> Vec<ScribeWrite> {
        let execution = ExecutionId::new_v7();
        (0..8)
            .flat_map(|_| detail(background(), execution))
            .collect()
    }

    /// Every one of the four writers holds its eight deliveries at once while Scribe withholds acknowledgements, never more
    /// per writer nor more than the process ceiling in all, and encoding alone
    /// frees no capacity; releasing acknowledgements drains every slice.
    ///
    /// # Panics
    ///
    /// Panics when a writer cannot reach or exceeds its eight deliveries, the process ceiling is passed, a
    /// finished encoding returns capacity before its acknowledgement, or a
    /// row is lost.
    #[tokio::test]
    async fn delivery_limits_preserve_per_writer_ack_overlap() {
        let scribe = Arc::new(HeldAcks::new());
        let outbox = ScribeSink::bounded_outbox(
            Some(ScribeRoute::Local(Arc::clone(&scribe) as _, None)),
            SMALL_REQUEST_BYTES,
            ScribeSink::DEFAULT_LIMITS,
            None,
            None,
        );
        let tenants: Vec<DataTenantId> = (0..SCRIBE_WRITERS)
            .map(|_| DataTenantId::new_v7())
            .collect();
        for tenant in &tenants {
            for write in many_details() {
                outbox.stage(*tenant, write);
            }
        }
        let mut holding = scribe.holding.subscribe();
        tokio::time::timeout(
            Duration::from_secs(10),
            holding.wait_for(|held| *held == SCRIBE_DELIVERIES),
        )
        .await
        .expect("every writer reaches its deliveries")
        .expect("the Scribe is alive");
        for tenant in &tenants {
            assert_eq!(
                scribe.held(*tenant),
                FRAMES_IN_FLIGHT,
                "each writer holds its own deliveries"
            );
        }
        assert_eq!(
            outbox.sink().available_deliveries(),
            0,
            "encoded deliveries awaiting acknowledgement keep their capacity"
        );
        scribe.release.send_replace(true);
        settle(&outbox).await;
        let (peak, per_tenant) = scribe.peaks.lock().expect("peaks").clone();
        assert_eq!(peak, SCRIBE_DELIVERIES);
        assert!(
            per_tenant.values().all(|peak| *peak == FRAMES_IN_FLIGHT),
            "no writer passes its own deliveries: {per_tenant:?}"
        );
        assert_eq!(outbox.sink().available_deliveries(), SCRIBE_DELIVERIES);
        assert_eq!(
            output_results(&retained(scribe.inner.received())).len(),
            tenants.len() * 8 * DETAIL_RESULTS
        );
    }

    /// Proves a slice's frames await Scribe together rather than one at a
    /// time, never more than [`FRAMES_IN_FLIGHT`] at once, within the Scribe
    /// request ceiling, and that every summary is acknowledged after every detail row.
    ///
    /// # Panics
    ///
    /// Panics when frames are submitted one at a time, exceed the bound or
    /// the ceiling, lose a row, or a summary precedes a detail frame.
    #[tokio::test]
    async fn a_slice_keeps_a_bounded_number_of_frames_in_flight() {
        const ROUNDS: usize = 4;
        let scribe = Arc::new(Overlapping::default());
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            SMALL_REQUEST_BYTES,
        );
        let tenant = DataTenantId::new_v7();
        let attribution = background();
        let execution = ExecutionId::new_v7();
        for write in (0..ROUNDS).flat_map(|_| detail(attribution, execution)) {
            outbox.stage(tenant, write);
        }
        settle(&outbox).await;

        let frames = scribe.inner.received();
        assert!(
            frames.len() > FRAMES_IN_FLIGHT,
            "the slice needs more frames than may be in flight: {}",
            frames.len()
        );
        let peak = scribe.peak.load(Ordering::SeqCst);
        assert!(
            (2..=FRAMES_IN_FLIGHT).contains(&peak),
            "frames overlap within the bound: {peak}"
        );
        assert!(
            frames
                .iter()
                .all(|frame| frame.ipc.len() <= SMALL_REQUEST_BYTES),
            "every frame fits the Scribe request ceiling"
        );
        let summaries = frames
            .iter()
            .position(|frame| frame.table == "bifrost.verification.results")
            .expect("summaries were written");
        let rows = |table: &str| {
            frames
                .iter()
                .filter(|frame| frame.table == table)
                .map(|frame| frame.rows)
                .sum::<usize>()
        };
        assert!(
            frames[summaries..]
                .iter()
                .all(|frame| frame.table == "bifrost.verification.results"),
            "every summary follows every output frame"
        );
        assert_eq!(
            rows("bifrost.verification.execution_outputs"),
            ROUNDS * DETAIL_RESULTS
        );
        assert_eq!(
            rows("bifrost.verification.results"),
            ROUNDS * DETAIL_RESULTS
        );
    }

    /// Proves a single output row larger than the budget is still submitted
    /// alone and whole, and a terminal Scribe size refusal consumes it
    /// without retry while its summary is still written.
    ///
    /// # Panics
    ///
    /// Panics when the row is split, retried, or left staged.
    #[tokio::test]
    async fn an_unsplittable_row_is_submitted_whole_and_terminal_refusal_consumes_it() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::PayloadTooLarge {
            bytes: SMALL_REQUEST_BYTES + 1,
            limit: SMALL_REQUEST_BYTES,
        });
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            SMALL_REQUEST_BYTES,
        );
        outbox.stage(
            DataTenantId::new_v7(),
            drift_result(&uid(), background(), 0, SMALL_REQUEST_BYTES),
        );
        settle(&outbox).await;

        assert_eq!(
            scribe.attempts(),
            2,
            "the output and summary rows are each submitted once, whole"
        );
        let received = scribe.received();
        assert_eq!(
            received
                .iter()
                .map(|frame| frame.table.as_str())
                .collect::<Vec<_>>(),
            ["bifrost.verification.results"],
            "the refused output row is consumed"
        );
    }

    /// A peer Scribe that accepts every capture call and never answers,
    /// recording the batch id it holds.
    #[derive(Clone, Default)]
    struct SilentPeer {
        /// Batch ids of every call received.
        held: Arc<Mutex<Vec<String>>>,
    }

    #[wyrd_tonic::tonic::async_trait]
    impl ScribeCapturePeerService for SilentPeer {
        /// Records the call's batch id and never returns.
        ///
        /// # Errors
        ///
        /// Never returns.
        async fn ingest_capture(
            &self,
            request: Request<IngestCaptureRequest>,
        ) -> Result<Response<IngestCaptureResponse>, Status> {
            self.held
                .lock()
                .expect("held")
                .push(request.into_inner().batch_id);
            std::future::pending().await
        }
    }

    /// Serves `service` over mutual TLS under `ca` and `leaf` on a loopback
    /// port, returning its address.
    ///
    /// # Panics
    ///
    /// Panics when the listener or TLS server cannot start.
    async fn serve_peer<S>(
        ca: &BifrostPeerCa,
        leaf: &wyrd_dev_fixtures::peer_ca::BifrostPeerLeaf,
        service: ScribeCapturePeerServiceServer<S>,
    ) -> String
    where
        S: ScribeCapturePeerService,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("peer listener binds");
        let port = listener.local_addr().expect("listener address").port();
        let incoming = async_stream::stream! {
            loop {
                yield listener.accept().await.map(|(stream, _)| stream);
            }
        };
        let server = wyrd_tonic::server::mutual_tls_server(
            wyrd_tonic::server::MutualTlsServerConfig::from_pem(
                leaf.certificate_pem().as_bytes(),
                leaf.private_key_pem().as_bytes(),
                ca.ca_certificate_pem().as_bytes(),
            ),
        )
        .expect("mutual TLS server builds");
        tokio::spawn(
            server
                .clone()
                .add_service(service)
                .serve_with_incoming(incoming),
        );
        format!("https://127.0.0.1:{port}")
    }

    /// A ready Scribe lease for `node` answering at `address`.
    fn scribe_lease(node: u128, address: String) -> ClusterRoleLease {
        let now = Utc::now();
        ClusterRoleLease {
            key: ClusterNodeKey {
                node_id: NodeId::new(uuid::Uuid::from_u128(node)),
                role: ClusterRole::Scribe,
            },
            address,
            fencing_token: 1,
            capability_version: 1,
            capabilities: ClusterCapabilities::ScribeV1(ScribeCapabilitiesV1 {
                tail_protocol_version: 1,
            }),
            ready: true,
            started_at: now,
            heartbeat_at: now,
        }
    }

    /// Proves a silent peer cannot hold a tenant: the first ready Scribe
    /// accepts every call and never answers, each held frame times out and
    /// its slice is retried under the same batch ids on the next ready
    /// Scribe, where an oversized verification detail arrives as bounded frames with
    /// every row once and another tenant's capture is written too.
    ///
    /// # Panics
    ///
    /// Panics when a held frame is not retried under its id, a row is lost
    /// or repeated, a frame is over budget, or the other tenant's capture is
    /// missing.
    #[tokio::test]
    async fn a_silent_peer_times_out_and_the_slice_retries_on_the_next_scribe() {
        let ca = BifrostPeerCa::generate("scribe.peer.test").expect("peer CA");
        let leaf = ca.issue_leaf("scribe").expect("peer leaf");
        let silent = SilentPeer::default();
        let silent_address = serve_peer(
            &ca,
            &leaf,
            ScribeCapturePeerServiceServer::new(silent.clone()),
        )
        .await;
        let recording = Arc::new(RecordingScribe::default());
        let ready_address = serve_peer(
            &ca,
            &leaf,
            ScribeCapturePeerGrpc::new(Arc::clone(&recording) as _, None).into_server(),
        )
        .await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused.invalid/unused")
            .expect("a lazy pool never connects");
        let cluster = ClusterRegistry::new(
            vala_sql::postgres::ValaPostgres::from_pool(pool),
            NodeId::new(uuid::Uuid::now_v7()),
        );
        cluster.publish_snapshot_for_test(ClusterSnapshot::new(vec![
            scribe_lease(1, silent_address),
            scribe_lease(2, ready_address),
        ]));
        let peers = ScribePeers {
            cluster: Arc::new(cluster),
            tls: BifrostPeerTls::new(
                ca.ca_certificate_pem().as_bytes().to_vec(),
                ca.server_name().to_owned(),
                leaf.certificate_pem().as_bytes().to_vec(),
                secrecy::SecretString::from(leaf.private_key_pem().to_owned()),
            ),
            channels: Mutex::new(HashMap::new()),
            timeout: Duration::from_millis(300),
        };
        let outbox = route_outbox(ScribeRoute::Peer(peers), SMALL_REQUEST_BYTES);
        let tenant = DataTenantId::new_v7();
        let other = DataTenantId::new_v7();
        for write in detail(background(), ExecutionId::new_v7()) {
            outbox.stage(tenant, write);
        }
        outbox.stage(other, capture(other));
        settle(&outbox).await;

        let held = silent.held.lock().expect("held").clone();
        assert!(!held.is_empty(), "the silent peer held a frame");
        let received = recording.received();
        let acknowledged = received
            .iter()
            .map(|frame| frame.batch_id.to_string())
            .collect::<HashSet<_>>();
        assert!(
            held.iter().all(|id| acknowledged.contains(id)),
            "every held frame is retried under its batch id on the ready Scribe"
        );
        let (mine, others): (Vec<_>, Vec<_>) = retained(received)
            .into_iter()
            .partition(|frame| frame.tenant == tenant);
        assert_bounded_detail(&mine, DETAIL_RESULTS);
        let mut others = others
            .iter()
            .map(|frame| frame.table.as_str())
            .collect::<Vec<_>>();
        others.sort_unstable();
        assert_eq!(
            others,
            ["bifrost.gateway.calls", "bifrost.traces.spans"],
            "the other tenant's capture is written"
        );
    }

    /// Proves in-process refusals and peer status codes classify into the
    /// same retryable and terminal refusals, and an expired peer call, by
    /// either deadline code, retries.
    ///
    /// # Panics
    ///
    /// Panics when a refusal classifies differently.
    #[test]
    fn scribe_refusals_and_peer_codes_classify_alike() {
        let cases = [
            (
                ScribeError::IngestBusy {
                    table: String::new(),
                },
                ScribeRefusal::Saturated,
            ),
            (ScribeError::WalDiskFull, ScribeRefusal::Saturated),
            (ScribeError::IngressClosed, ScribeRefusal::Unavailable),
            (
                ScribeError::Internal {
                    detail: String::new(),
                },
                ScribeRefusal::Unavailable,
            ),
            (ScribeError::InvalidFrame, ScribeRefusal::Rejected),
        ];
        for (error, refusal) in cases {
            assert_eq!(ScribeRefusal::from_scribe(&error), refusal, "{error}");
            let status = bifrost_oracle::gate::IngestError::from_scribe(error).into_status();
            assert_eq!(ScribeRefusal::from_code(status.code()), refusal, "{status}");
        }
        for code in [Code::DeadlineExceeded, Code::Cancelled] {
            assert_eq!(ScribeRefusal::from_code(code), ScribeRefusal::Unavailable);
        }
    }
}
