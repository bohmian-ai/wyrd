//! An administrator investigates Gateway calls with payload capture off and
//! reads the quota state enforcement holds: each call still records one
//! non-content `bifrost.gateway.calls` row, a call the request limit refuses
//! is recorded as an authenticated refusal, and `Gateway::status` reports the
//! limit, consumption, remaining allowance, reset, refusal code, freshness and
//! recording counts the answering server holds.

use std::collections::BTreeSet;
use std::num::NonZeroU64;

use wyrd_ai::Gateway;
use wyrd_ai::bifrost::BifrostOptions;
use wyrd_ai::gateway_admin::{
    GatewayCaptureMode, GatewayCapturePolicyWrite, GatewayDecimal, GatewayGovernancePolicy,
    GatewayLimit, GatewayLimitSubject, GatewayPolicyTarget, GatewayQuotaMeasure, GatewayQuotaScope,
    UnknownCostPolicy,
};

use super::Inference;

/// One recorded call's non-content facts.
#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
struct Recorded {
    /// Terminal outcome.
    outcome: String,
    /// Whether policy refused the call before dispatch.
    refused: bool,
    /// Stable refusal or failure code.
    error_code: Option<String>,
    /// Provider attempts made.
    attempt_count: i64,
    /// Structured attempt summaries.
    attempts: i64,
    /// Whether a request or response payload was captured.
    payload: bool,
    /// Usage amounts the provider reported.
    usage_amounts: Option<i64>,
}

/// With capture disabled, a served call and a call the request limit refuses
/// each record one metadata row, and status reports the request quota as
/// enforcement holds it, labelled approximate.
///
/// # Panics
/// Panics when a recorded fact or a status value differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn disabled_capture_records_metadata_and_status_reports_quota() {
    let inference = Inference::start().await;
    let gateway = Gateway::connect_with(&inference.deployment.admin())
        .await
        .expect("handle connects");
    gateway
        .put_capture_policy(&GatewayCapturePolicyWrite {
            mode: GatewayCaptureMode::Disabled,
            payload_fields: BTreeSet::new(),
        })
        .await
        .expect("capture turns off");
    gateway
        .put_governance_policy(&GatewayGovernancePolicy {
            limits: vec![GatewayLimit {
                subject: GatewayLimitSubject::Tenant,
                target: GatewayPolicyTarget::All,
                requests_per_minute: Some(NonZeroU64::MIN),
                tokens_per_minute: None,
                concurrent_calls: None,
            }],
            budgets: Vec::new(),
            pricing: Vec::new(),
            unknown_cost: UnknownCostPolicy::AllowUnpriced,
            catalog_revision: None,
        })
        .await
        .expect("governance puts");

    let admin = inference.deployment.admin();
    assert_eq!(inference.ask_openai(&admin).await.0, 200);
    assert_eq!(inference.ask_openai(&admin).await.0, 429);

    let status = gateway.status().await.expect("status reads");
    let quota = status
        .quotas
        .iter()
        .find(|quota| quota.measure == GatewayQuotaMeasure::RequestsPerMinute)
        .expect("the request limit is reported");
    assert!(matches!(
        &quota.scope,
        GatewayQuotaScope::Limit {
            subject: GatewayLimitSubject::Tenant,
            target: GatewayPolicyTarget::All
        }
    ));
    assert_eq!(quota.limit, GatewayDecimal::new("1").expect("decimal"));
    assert_eq!(
        quota.consumed,
        Some(GatewayDecimal::new("1").expect("decimal"))
    );
    assert_eq!(
        quota.remaining,
        Some(GatewayDecimal::new("0").expect("decimal"))
    );
    assert_eq!(quota.refusal_code, "WYRD_GATEWAY_429_LIMIT_EXCEEDED");
    assert!(quota.resets_at.is_some() && quota.approximate && quota.currency.is_none());
    assert!(
        status
            .deployments
            .iter()
            .all(|deployment| !deployment.cooling_down),
        "deployment cooldown is reported per deployment"
    );

    inference
        .deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let recorded: Vec<Recorded> = wyrd_ai::Bifrost::connect_with(&admin, BifrostOptions::default())
        .await
        .expect("Bifrost connects")
        .sql_as(
            "SELECT outcome, refused, error_code, attempt_count, \
                 CAST(array_length(attempts) AS BIGINT) AS attempts, \
                 request_payload IS NOT NULL OR response_payload IS NOT NULL AS payload, \
                 CAST(array_length(usage) AS BIGINT) AS usage_amounts \
                 FROM bifrost.gateway.calls ORDER BY started_at",
            &[],
        )
        .await
        .expect("calls read back");
    assert_eq!(
        recorded,
        [
            Recorded {
                outcome: "succeeded".to_owned(),
                refused: false,
                error_code: None,
                attempt_count: 1,
                attempts: 1,
                payload: false,
                usage_amounts: Some(2),
            },
            Recorded {
                outcome: "failed".to_owned(),
                refused: true,
                error_code: Some("WYRD_GATEWAY_429_LIMIT_EXCEEDED".to_owned()),
                attempt_count: 0,
                attempts: 0,
                payload: false,
                usage_amounts: None,
            },
        ]
    );
    let recording = gateway.status().await.expect("status reads").recording;
    assert_eq!((recording.staged, recording.dropped), (2, 0));
}
