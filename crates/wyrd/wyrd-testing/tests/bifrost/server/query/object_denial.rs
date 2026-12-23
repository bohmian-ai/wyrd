//! The refusal a server-owned query records when its context lacks a table grant.

use bifrost_oracle::oracle::AuthorizedQueryContext;
use wyrd_runtime::permission::PermissionSet;
use wyrd_runtime::{Permission, Principal, PrincipalKind};
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::AuthMethod;
use wyrd_testing::WyrdTestServer;

use super::{
    LOGS_SQL, QUERY_FORBIDDEN, QUERY_OPERATION, ServerJourneyError, TRACES_SQL,
    journey_delegation_chain, request,
};

/// A server-owned query whose context grants only `logs_uid` reads logs and is
/// refused traces, leaving exactly one attributed denial.
///
/// The context carries its own principal, credential, delegation chain and
/// executor, so the retained record is compared with values this test chose.
///
/// # Errors
///
/// Returns a query or audit-read failure.
///
/// # Panics
///
/// Panics when the granted table is refused, the ungranted one yields a batch
/// or discloses its name, SQL or credential, or the request retains anything
/// but one denied `bifrost_query:read` record with that attribution.
pub(super) async fn prove_scheduled_object_denial(
    server: &WyrdTestServer,
    logs_uid: uuid::Uuid,
) -> Result<(), ServerJourneyError> {
    let tenant = server.data_tenant_id();
    let credential = uuid::Uuid::now_v7();
    let subject = PrincipalId::new(uuid::Uuid::now_v7());
    let executor = PrincipalId::new(uuid::Uuid::now_v7());
    let chain = journey_delegation_chain();
    let context = || -> Result<AuthorizedQueryContext, ServerJourneyError> {
        let mut principal = Principal::new(
            subject,
            PrincipalKind::User,
            tenant,
            PermissionSet::from_iter([Permission {
                scope: wyrd_runtime::PermissionScope::Bifrost(
                    wyrd_runtime::BifrostPermissionScope::Table(wyrd_runtime::BifrostTableScope {
                        catalog: "bifrost".to_owned(),
                        schema: "logs".to_owned(),
                        table_uid: logs_uid,
                    }),
                ),
                ..Permission::bifrost_query_read()
            }]),
        );
        principal.credential_id = Some(credential);
        Ok(AuthorizedQueryContext::try_new(
            principal,
            tenant,
            RequestId::now_v7(),
            None,
            AuthMethod::Internal,
            Permission::bifrost_query_read(),
        )?
        .with_delegation_chain(chain.clone())
        .executed_by(Some(executor)))
    };
    let runner = |context| {
        AuthorizedQueryRunner::new(
            std::sync::Arc::clone(&server.state().bifrost),
            context,
            tokio_util::sync::CancellationToken::new(),
        )
    };

    let allowed = runner(context()?).run(request(LOGS_SQL)).await?;
    assert_eq!(
        allowed.terminal.outcome,
        wyrd_spec::vala::api::QueryTerminalOutcome::Success
    );

    let denied = context()?;
    let request_id = denied.request_id.to_string();
    let mut batches = 0;
    let error = runner(denied)
        .run_with(request(TRACES_SQL), |_| {
            batches += 1;
            Ok(())
        })
        .await
        .expect_err("a logs-only context reads no traces");
    assert_eq!(batches, 0, "a refused read hands over no batch");
    assert_eq!(error.code(), QUERY_FORBIDDEN);
    let disclosed = format!("{error} {error:?}");
    for private in ["traces", "spans", TRACES_SQL, &credential.to_string()] {
        assert!(
            !disclosed.contains(private),
            "the refusal discloses {private}: {disclosed}"
        );
    }

    server.await_audit_retained().await?;
    let records = server
        .retained_audit_records(
            tenant,
            "operation, permission, outcome, sub_principal_id, act_principal_id, \
             credential_id, detail",
            &format!("wyrd_request_id = '{request_id}'"),
        )
        .await?;
    let [record] = records.as_slice() else {
        return Err(format!("one retained record for {request_id}, got {records:?}").into());
    };
    let (detail, fields) = record.split_last().ok_or("the record has columns")?;
    assert_eq!(
        fields,
        [
            QUERY_OPERATION.to_owned(),
            "bifrost_query:read".to_owned(),
            "denied".to_owned(),
            subject.to_string(),
            executor.to_string(),
            credential.to_string(),
        ]
        .map(Some)
    );
    let detail: serde_json::Value = serde_json::from_str(
        detail
            .as_deref()
            .ok_or("the denial records its delegation")?,
    )?;
    assert_eq!(
        detail["delegation_chain"]
            .as_array()
            .ok_or("the denial records its delegation chain")?
            .iter()
            .map(|step| step["principal_id"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>(),
        chain
            .iter()
            .map(|step| step.principal.id.to_string())
            .collect::<Vec<_>>(),
        "{detail}"
    );
    Ok(())
}
