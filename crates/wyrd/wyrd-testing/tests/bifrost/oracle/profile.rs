//! Tier-1 journeys: executed query profiles and query history.
//!
//! A caller opts one query into profiling and receives, on that query's own
//! terminal, the operator graph its execution actually ran: distinct nodes
//! and distributed stages, each node's measured metrics, and honest coverage
//! when the run ends early. The same document is recorded asynchronously in
//! `bifrost.system.query_profiles` and reopened later by request identity
//! without running anything. Reopening requires the creator or `audit:read`
//! history authority, and always the reader's current permission on every
//! source the query read.

use std::time::Duration;

use vala_sql::queries::olap_catalog::ExecutionGrant;
use wyrd_client::Bifrost;
use wyrd_client::bifrost::BifrostClientError;
use wyrd_runtime::Permission;
use wyrd_server_foundation::ServerTarget;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryClass, QueryParam, QueryTerminalOutcome};
use wyrd_spec::vala::query_profile::{
    QueryExecutionProfile, QueryProfileCompleteness, QueryProfileGap, QueryProfileHistoryEntry,
};
use wyrd_testing::WyrdTestServer;
use wyrd_testing::verification::execution_read;

use crate::analytical_activation::sdk_code;
use crate::peer_cluster::PeerCluster;
use crate::support::{JourneyError, client_from_bootstrap, public_client, render_rows};

/// Pod index that plans, admits, coordinates, and records every query.
const COORDINATOR: usize = 0;

/// Pod indices reached only as remote execution followers.
const PEER_FOLLOWERS: [usize; 2] = [1, 2];

/// Pod index that owns ingest and publication for the fixture table.
const PEER_SCRIBE: usize = 3;

/// How long a recorded profile may take to become reopenable.
const RECORDING_DEADLINE: Duration = Duration::from_mins(1);

/// Catalog code of a profile that was never recorded or is no longer visible.
const NOT_FOUND: &str = "WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND";

/// Catalog code of a reader refused a recorded profile.
const FORBIDDEN: &str = "WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN";

/// One profiled distributed query reports its own execution, keeps that
/// document in history, and reports cancellation and recording loss honestly.
///
/// # Panics
///
/// Panics when a profile, its history, or the query result diverges from
/// that contract.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn profiled_query_reports_and_records_its_own_execution() {
    prove_profiled_execution()
        .await
        .expect("query profile journey");
}

/// Drives [`profiled_query_reports_and_records_its_own_execution`].
///
/// # Errors
///
/// Returns the first claim that broke.
async fn prove_profiled_execution() -> Result<(), JourneyError> {
    let mut cluster = PeerCluster::start_with_slots(&[
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostQuery, Some(2)),
        (ServerTarget::BifrostIngest, None),
    ])
    .await?;
    let table = format!("profiled_{}", uuid::Uuid::now_v7().simple());
    cluster.register_table(PEER_SCRIBE, &table).await?;
    // Two published objects make the grouped read Analytical.
    cluster.ingest_rows(PEER_SCRIBE, &table, 0, 12, 3).await?;
    cluster.ingest_rows(PEER_SCRIBE, &table, 0, 12, 3).await?;
    cluster.refresh_snapshots().await?;
    let api_key = cluster.provision_public_api_key("profile-caller").await?;
    let client = public_client(cluster.server(COORDINATOR)?, &api_key)?;
    let bifrost = Bifrost::query_only(&client);
    let sql = format!(
        "SELECT filter_key, COUNT(*) AS matched FROM bifrost.bifrost.{table} \
         WHERE filter_key <> $1 GROUP BY filter_key ORDER BY filter_key"
    );
    let bound = [QueryParam::String("secret_bind_value".to_owned())];

    // S01b: profiling is an opt-in; an ordinary query carries no document.
    let ordinary = bifrost.sql(&sql, &bound).await?;
    if ordinary.terminal().profile.is_some() {
        return Err("an unrequested query carried a profile".into());
    }

    // S01a: one execution yields both the rows and the profile.
    let attempts = cluster.attempt_counts(COORDINATOR)?;
    let profiled = bifrost.sql_profiled(&sql, &bound).await?;
    let after = cluster.attempt_counts(COORDINATOR)?;
    if after.0 != attempts.0 + 1 {
        return Err(
            format!("the profiled query admitted {attempts:?} -> {after:?} attempts").into(),
        );
    }
    if rows(profiled.batches())? != rows(ordinary.batches())? {
        return Err("profiling changed the query result".into());
    }
    let terminal = profiled.terminal();
    if terminal.query_class != QueryClass::Analytical {
        return Err(format!("the fixture query settled {:?}", terminal.query_class).into());
    }
    let profile = terminal
        .profile
        .as_deref()
        .ok_or("a profiled query's terminal carried no profile")?;
    expect_executed_graph(profile)?;

    // S02c (administrator creator): reopening returns the recorded document
    // and runs nothing.
    let leases: Vec<_> = PEER_FOLLOWERS
        .iter()
        .map(|index| cluster.graph_leases(*index).map(|leases| leases.0))
        .collect::<Result<_, _>>()?;
    let reopened = await_recorded(&bifrost, &profile.request_id).await?;
    if reopened.profile != *profile {
        return Err("the reopened profile differs from the terminal's".into());
    }
    if cluster.attempt_counts(COORDINATOR)?.0 != after.0
        || PEER_FOLLOWERS.iter().zip(&leases).any(|(index, before)| {
            cluster
                .graph_leases(*index)
                .map_or(true, |now| now.0 != *before)
        })
    {
        return Err("reopening a profile executed the query again".into());
    }

    // S02b: a lost recording leaves the query and its terminal profile intact
    // and is visible as a profile history does not hold.
    cluster
        .server(COORDINATOR)?
        .lose_next_query_profile_recording()?;
    let lost = bifrost.sql_profiled(&sql, &bound).await?;
    if lost.terminal().profile.is_none() || rows(lost.batches())? != rows(ordinary.batches())? {
        return Err("a lost recording changed the query's own result".into());
    }
    let witness = bifrost.sql_profiled(&sql, &bound).await?;
    await_recorded(&bifrost, &profiled_id(&witness)?).await?;
    expect_code(
        bifrost.profile(&profiled_id(&lost)?).await,
        NOT_FOUND,
        "lost",
    )?;

    // S02a: a run held past its deadline ends at that deadline and records
    // the facts it has, marked partial, without waiting for remote metrics.
    cluster.arm_execute_pause(PEER_FOLLOWERS[0])?;
    let held = {
        let client = public_client(cluster.server(COORDINATOR)?, &api_key)?;
        let request = BifrostQueryRequest {
            sql: sql.clone(),
            params: bound.to_vec(),
            deadline_ms: Some(3_000),
            profile: true,
            row_limit: None,
        };
        tokio::spawn(async move {
            let mut stream = Bifrost::query_only(&client).query(&request).await?;
            while stream.next_batch().await?.is_some() {}
            Ok::<_, BifrostClientError>(stream.terminal().cloned())
        })
    };
    cluster.await_execute_paused(PEER_FOLLOWERS[0]).await?;
    let running = bifrost.running().await?;
    let [summary] = running.as_slice() else {
        return Err(format!("expected the one held query running, saw {running:?}").into());
    };
    let held_id = summary.request_id.clone();
    let settled = tokio::time::timeout(Duration::from_secs(30), held).await;
    cluster.release_execute_pause(PEER_FOLLOWERS[0])?;
    match settled {
        Ok(Ok(Err(error))) if sdk_code(&error) == "WYRD_VALA_504_QUERY_TIMEOUT" => {}
        other => return Err(format!("the held query settled {other:?}").into()),
    }
    let partial = await_recorded(&bifrost, &held_id).await?.profile;
    if partial.outcome != QueryTerminalOutcome::Failed
        || partial.coverage.metrics == QueryProfileCompleteness::Complete
        || !partial
            .coverage
            .gaps
            .contains(&QueryProfileGap::NotCompleted)
    {
        return Err(format!("the timed-out profile claims {:?}", partial.coverage).into());
    }

    cluster.shutdown().await?;
    Ok(())
}

/// Reopening history requires creator or explicit history authority and the
/// reader's current permission on every source the query read.
///
/// # Panics
///
/// Panics when a reader is admitted or refused against that rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn profile_history_requires_reader_authority_and_current_source_rights() {
    prove_history_authority()
        .await
        .expect("profile history authority journey");
}

/// Drives [`profile_history_requires_reader_authority_and_current_source_rights`].
///
/// # Errors
///
/// Returns the first claim that broke.
async fn prove_history_authority() -> Result<(), JourneyError> {
    let server = WyrdTestServer::builder().start_bound().await?;
    let tenant = server.data_tenant_id();
    for (namespace, name) in [
        ("traces", "spans"),
        ("logs", "records"),
        ("gateway", "calls"),
    ] {
        server
            .ensure_builtin_table_for_test(tenant, namespace, name)
            .await?;
    }
    let spans_uid = server
        .state()
        .bifrost_catalog()
        .ok_or("server composed no Bifrost catalog")?
        .ensure_builtin(
            tenant,
            bifrost_oracle::tables::builtin_table("traces", "spans")
                .ok_or("no canonical bifrost.traces.spans definition")?,
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await?;
    let source = Permission {
        resource: wyrd_runtime::Resource::BifrostQuery,
        action: wyrd_runtime::Action::Read,
        scope: wyrd_runtime::PermissionScope::Bifrost(wyrd_runtime::BifrostPermissionScope::Table(
            wyrd_runtime::BifrostTableScope {
                catalog: "bifrost".to_owned(),
                schema: "traces".to_owned(),
                table_uid: uuid::Uuid::from_bytes(*spans_uid.as_bytes()),
            },
        )),
    };
    // Admission alone: query read over a schema the profiled query never
    // reads, so a reader keeps reaching the route after its source is revoked.
    let admission = Permission {
        resource: wyrd_runtime::Resource::BifrostQuery,
        action: wyrd_runtime::Action::Read,
        scope: wyrd_runtime::PermissionScope::Bifrost(
            wyrd_runtime::BifrostPermissionScope::Schema(wyrd_runtime::BifrostSchemaScope {
                catalog: "bifrost".to_owned(),
                schema: "logs".to_owned(),
            }),
        ),
    };
    server.seed_role("profile_source", &[source]).await?;
    server.seed_role("profile_admission", &[admission]).await?;
    server
        .seed_role("profile_history", &[Permission::audit_read()])
        .await?;
    let creator = server
        .bootstrap_service_in_tenant(
            tenant,
            "profile-creator",
            &["profile_source", "profile_admission"],
        )
        .await?;
    let viewer = server
        .bootstrap_service_in_tenant(
            tenant,
            "profile-viewer",
            &["profile_source", "profile_admission"],
        )
        .await?;
    let creator_client = client_from_bootstrap(&server, creator.clone())?;
    let viewer_client = client_from_bootstrap(&server, viewer.clone())?;
    let creator_bifrost = Bifrost::query_only(&creator_client);
    let viewer_bifrost = Bifrost::query_only(&viewer_client);

    let profiled = creator_bifrost
        .sql_profiled(
            "SELECT name, COUNT(*) AS calls FROM bifrost.traces.spans GROUP BY name",
            &[],
        )
        .await?;
    let request_id = profiled_id(&profiled)?;
    // S02c: the creator holding its source rights reopens it.
    await_recorded(&creator_bifrost, &request_id).await?;
    // S02d: source rights alone are not history authority.
    expect_code(
        viewer_bifrost.profile(&request_id).await,
        FORBIDDEN,
        "viewer",
    )?;
    // S02e: explicit history authority admits the viewer.
    server.grant_role(&viewer, "profile_history").await?;
    await_outcome(&viewer_bifrost, &request_id, None, "granted viewer").await?;
    // S02f: revoking the source denies both access paths.
    server.revoke_role(&viewer, "profile_source").await?;
    await_outcome(
        &viewer_bifrost,
        &request_id,
        Some(FORBIDDEN),
        "revoked viewer",
    )
    .await?;
    server.revoke_role(&creator, "profile_source").await?;
    await_outcome(
        &creator_bifrost,
        &request_id,
        Some(FORBIDDEN),
        "revoked creator",
    )
    .await?;

    // An administrator whose credential no longer reaches payload columns
    // holds history authority and every table read, and is still refused a
    // profile of a payload read.
    let admin = server
        .bootstrap_service_in_tenant(tenant, "profile-admin", &["admin"])
        .await?;
    let admin_client = client_from_bootstrap(&server, admin)?;
    let admin_bifrost = Bifrost::query_only(&admin_client);
    let payload = admin_bifrost
        .sql_profiled(
            "SELECT request_payload ->> 'model' AS model FROM bifrost.gateway.calls",
            &[],
        )
        .await?;
    let payload_id = profiled_id(&payload)?;
    await_recorded(&admin_bifrost, &payload_id).await?;
    let (_, narrowed_key) = server
        .bootstrap_user_key(
            "profile-narrowed-admin",
            &["admin"],
            &["bifrost_query:read", "bifrost_table:read", "audit:read"],
        )
        .await?;
    let narrowed_client = public_client(&server, &narrowed_key)?;
    let narrowed = Bifrost::query_only(&narrowed_client);
    expect_code(
        narrowed.profile(&payload_id).await,
        FORBIDDEN,
        "narrowed admin",
    )?;
    server.shutdown().await?;
    Ok(())
}

/// An execution that relied on more source permissions than one retained
/// document carries succeeds with its bounded terminal profile, but is never
/// reopenable from history, even by an administrator holding every right: a
/// truncated set would keep admitting readers after an omitted source was
/// revoked.
///
/// # Panics
///
/// Panics when the overflowing profile is retained or the query fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn profile_history_never_retains_an_incomplete_source_set() {
    prove_incomplete_sources_not_retained()
        .await
        .expect("incomplete source history journey");
}

/// Drives [`profile_history_never_retains_an_incomplete_source_set`].
///
/// # Errors
///
/// Returns the first claim that broke.
async fn prove_incomplete_sources_not_retained() -> Result<(), JourneyError> {
    use wyrd_runtime::{CardPermissionScope, PermissionScope};
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;
    use wyrd_spec::vala::query_profile::MAX_QUERY_PROFILE_SOURCE_PERMISSIONS;

    let server = WyrdTestServer::builder().start_bound().await?;
    let tenant = server.data_tenant_id();
    for (namespace, name) in [("verification", "executions"), ("logs", "records")] {
        server
            .ensure_builtin_table_for_test(tenant, namespace, name)
            .await?;
    }
    // One past the bound: each Card family's execution read is a distinct
    // source permission of a verification read.
    let mut sources = Vec::new();
    for index in 0..=MAX_QUERY_PROFILE_SOURCE_PERMISSIONS {
        sources.push(Permission::executions_read_any().at(PermissionScope::Card(
            CardPermissionScope::family(
                CardKind::Service,
                CardName::new(format!("profiled-service-{index}"))?,
            ),
        )));
    }
    let admission = Permission {
        resource: wyrd_runtime::Resource::BifrostQuery,
        action: wyrd_runtime::Action::Read,
        scope: wyrd_runtime::PermissionScope::Bifrost(
            wyrd_runtime::BifrostPermissionScope::Schema(wyrd_runtime::BifrostSchemaScope {
                catalog: "bifrost".to_owned(),
                schema: "logs".to_owned(),
            }),
        ),
    };
    sources.push(execution_read(tenant, ExecutionGrant::Summary));
    server.seed_role("profile_many_sources", &sources).await?;
    server.seed_role("profile_admission", &[admission]).await?;
    let creator = server
        .bootstrap_service_in_tenant(
            tenant,
            "profile-many-sources",
            &["profile_many_sources", "profile_admission"],
        )
        .await?;
    let creator_client = client_from_bootstrap(&server, creator)?;
    let creator_bifrost = Bifrost::query_only(&creator_client);
    let admin = server
        .bootstrap_service_in_tenant(tenant, "profile-sources-admin", &["admin"])
        .await?;
    let admin_client = client_from_bootstrap(&server, admin)?;
    let admin_bifrost = Bifrost::query_only(&admin_client);

    let overflowing = creator_bifrost
        .sql_profiled(
            "SELECT COUNT(*) AS results FROM bifrost.verification.executions",
            &[],
        )
        .await?;
    if overflowing.terminal().outcome != QueryTerminalOutcome::Success {
        return Err(format!("the query ended {:?}", overflowing.terminal().outcome).into());
    }
    let profile = overflowing
        .terminal()
        .profile
        .as_deref()
        .ok_or("the terminal carried no profile")?;
    if profile.source_permissions.len() != MAX_QUERY_PROFILE_SOURCE_PERMISSIONS {
        return Err(format!(
            "the terminal profile carried {} source permissions",
            profile.source_permissions.len()
        )
        .into());
    }
    let overflowing_id = profile.request_id.clone();
    // A later profile is recorded, so the earlier one had its chance.
    let witness = profiled_id(
        &admin_bifrost
            .sql_profiled("SELECT COUNT(*) AS records FROM bifrost.logs.records", &[])
            .await?,
    )?;
    await_recorded(&admin_bifrost, &witness).await?;
    expect_code(
        admin_bifrost.profile(&overflowing_id).await,
        NOT_FOUND,
        "administrator",
    )?;
    expect_code(
        creator_bifrost.profile(&overflowing_id).await,
        NOT_FOUND,
        "creator",
    )?;
    server.shutdown().await?;
    Ok(())
}

/// A profile recorded before the deployment's visibility window is no
/// longer reopenable, while a newer one still is.
///
/// # Panics
///
/// Panics when an expired profile is returned or a current one is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn profile_history_hides_profiles_past_retention() {
    prove_retention().await.expect("profile retention journey");
}

/// Drives [`profile_history_hides_profiles_past_retention`].
///
/// # Errors
///
/// Returns the first claim that broke.
async fn prove_retention() -> Result<(), JourneyError> {
    let server = WyrdTestServer::builder().start_bound().await?;
    let tenant = server.data_tenant_id();
    server
        .ensure_builtin_table_for_test(tenant, "traces", "spans")
        .await?;
    let admin = server
        .bootstrap_service_in_tenant(tenant, "profile-retention", &["admin"])
        .await?;
    let client = client_from_bootstrap(&server, admin)?;
    let bifrost = Bifrost::query_only(&client);
    let sql = "SELECT COUNT(*) AS spans FROM bifrost.traces.spans";
    let old = profiled_id(&bifrost.sql_profiled(sql, &[]).await?)?;
    await_recorded(&bifrost, &old).await?;
    let window = Duration::from_secs(5);
    server.set_query_profile_retention_for_test(window);
    tokio::time::sleep(window).await;
    let current = profiled_id(&bifrost.sql_profiled(sql, &[]).await?)?;
    await_recorded(&bifrost, &current).await?;
    expect_code(bifrost.profile(&old).await, NOT_FOUND, "expired")?;
    server.shutdown().await?;
    Ok(())
}

/// The request identity a profiled result's terminal profile names.
///
/// # Errors
///
/// Returns a message when the terminal carries no profile.
fn profiled_id(result: &wyrd_client::bifrost::QueryResult) -> Result<RequestId, JourneyError> {
    Ok(result
        .terminal()
        .profile
        .as_deref()
        .ok_or("a profiled query's terminal carried no profile")?
        .request_id
        .clone())
}

/// Checks that `profile` describes one successful executed graph.
///
/// # Errors
///
/// Returns the first broken structural, identity, or redaction claim.
fn expect_executed_graph(profile: &QueryExecutionProfile) -> Result<(), JourneyError> {
    if profile.outcome != QueryTerminalOutcome::Success {
        return Err(format!(
            "the profile names {} {:?}",
            profile.request_id, profile.outcome
        )
        .into());
    }
    if profile.coverage.metrics != QueryProfileCompleteness::Complete {
        return Err(format!("a completed run reported {:?}", profile.coverage).into());
    }
    let mut ids: Vec<u32> = profile.nodes.iter().map(|node| node.id).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != profile.nodes.len() {
        return Err("two nodes share one identity".into());
    }
    let aggregates = profile
        .nodes
        .iter()
        .filter(|node| node.operator == "AggregateExec")
        .count();
    if aggregates < 2 {
        return Err(
            format!("partial and final aggregation collapsed into {aggregates} node").into(),
        );
    }
    if profile.stages.is_empty()
        || !profile.nodes.iter().any(|node| {
            node.stage
                .is_some_and(|stage| profile.stages.iter().any(|known| known.id == stage))
        })
    {
        return Err(format!("a distributed run reported stages {:?}", profile.stages).into());
    }
    if profile
        .edges
        .iter()
        .any(|edge| !ids.contains(&edge.from) || !ids.contains(&edge.to))
    {
        return Err("an edge names an unknown node".into());
    }
    if !profile.nodes.iter().any(|node| {
        node.metrics.iter().any(|metric| {
            metric.name == "output_rows"
                && metric.basis == wyrd_spec::vala::query_profile::QueryProfileBasis::Actual
        })
    }) {
        return Err("no node reported its measured output rows".into());
    }
    let document = serde_json::to_string(profile)?;
    for secret in ["secret_bind_value", "tenants/", ".parquet"] {
        if document.contains(secret) {
            return Err(format!("the profile exposes {secret}: {document}").into());
        }
    }
    Ok(())
}

/// Every row of `batches`, rendered.
///
/// # Errors
///
/// Returns the formatter error for a column it cannot render.
fn rows(batches: &[arrow::record_batch::RecordBatch]) -> Result<Vec<Vec<String>>, JourneyError> {
    let mut rows = Vec::new();
    for batch in batches {
        rows.extend(render_rows(batch)?);
    }
    Ok(rows)
}

/// Polls until `id`'s recorded profile is reopenable.
///
/// # Errors
///
/// Returns the last refusal once [`RECORDING_DEADLINE`] passes, or any
/// refusal other than not-yet-recorded at once.
async fn await_recorded(
    bifrost: &Bifrost,
    id: &RequestId,
) -> Result<QueryProfileHistoryEntry, JourneyError> {
    let deadline = tokio::time::Instant::now() + RECORDING_DEADLINE;
    loop {
        match bifrost.profile(id).await {
            Ok(entry) => return Ok(entry),
            Err(error)
                if sdk_code(&error) == NOT_FOUND && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => return Err(format!("profile {id} was never reopenable: {error}").into()),
        }
    }
}

/// Polls until `id` reopens with `expected` (`None` for success), absorbing
/// the propagation of a grant change.
///
/// # Errors
///
/// Returns the last outcome once [`RECORDING_DEADLINE`] passes.
async fn await_outcome(
    bifrost: &Bifrost,
    id: &RequestId,
    expected: Option<&str>,
    case: &str,
) -> Result<(), JourneyError> {
    let deadline = tokio::time::Instant::now() + RECORDING_DEADLINE;
    loop {
        let outcome = bifrost.profile(id).await;
        let code = outcome.as_ref().err().map(sdk_code);
        if code == expected {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{case} reopened as {outcome:?}, expected {expected:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Requires `outcome` to be refused with catalog `code`.
///
/// # Errors
///
/// Returns a message naming `case` and the actual outcome.
fn expect_code(
    outcome: Result<QueryProfileHistoryEntry, BifrostClientError>,
    code: &str,
    case: &str,
) -> Result<(), JourneyError> {
    match outcome {
        Err(error) if sdk_code(&error) == code => Ok(()),
        other => Err(format!("{case} profile reopened as {other:?}, expected {code}").into()),
    }
}
