//! Oracle journeys — sorted `LIMIT` over a large multi-day table whose days
//! are published, hot and live at once.
//!
//! Module of the `oracle` binary; see `main.rs` for the capability it proves
//! and `support.rs` for the fixtures it shares.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bifrost_oracle::forge::ForgeConfig;
use bifrost_oracle::tables::github::{AdmissionDisposition, FrozenMember, PullRequestReview};
use chrono::{DateTime, Utc};
use serde_json::json;
use wyrd_client::WyrdClient;
use wyrd_server_outbox::scribe_outbox::{ScribeSink, ScribeTable, ScribeWrite};
use wyrd_server_verification::results::ResultRun;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::card::verifier::Check;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, VerificationResultId};
use wyrd_spec::reference::CardRef;
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::VerificationVerdict;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, ExecutedRequirement, RequirementOutcome, RequirementResult,
};
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::{BifrostClusterSpec, ScribeCacheMode, WyrdTestCluster};
use wyrd_testing::verification::{RecordedExecution, VerificationFixture, execution_at, recorded};

use crate::support::{JourneyError, client, compact_sealed_batch, file_tier_counts, render_rows};

/// Days of history: day 0 is today and stays live, day 1 is flushed hot,
/// and days 2 and older are published.
const DAYS: i64 = 30;

/// Generations the active pull request admits per day.
const ACTIVE_PER_DAY: i64 = 40;

/// Unrelated generations per day, spread over other repositories, numbers
/// and a second host.
const UNRELATED_PER_DAY: i64 = 300;

/// Results of unrelated bindings per day.
const UNRELATED_RESULTS_PER_DAY: i64 = 60;

/// The provider host the pull requests under test live on.
const HOST: &str = "github.com";

/// The stable base repository id of the pull requests under test.
const REPOSITORY: &str = "4201";

/// The active pull request: it admits on every day, its newest generations
/// are live.
const ACTIVE: i64 = 7;

/// The inactive pull request: it admitted only on the three oldest days.
const INACTIVE: i64 = 8;

/// Oracle query families every measured read reports.
const SCAN_FAMILIES: &[&str] = &[
    "oracle_query_profiles_total",
    "oracle_query_files_scanned_total",
    "oracle_query_row_groups_scanned_total",
    "oracle_query_row_groups_pruned_total",
    "oracle_query_row_groups_pruned_bloom_total",
    "oracle_query_rows_pruned_page_index_total",
    "oracle_query_bytes_scanned_total",
    "oracle_query_rows_total",
    "bifrost_footer_cache_hits_total",
    "bifrost_footer_cache_misses_total",
];

/// Sorted `LIMIT` reads over a large table spanning published, hot and live
/// days return the newest rows exactly, and the work each read does is
/// recorded.
///
/// About ten thousand single-execution review generations over thirty days
/// and some three thousand results are written through the production
/// Scribe outbox: days two and older are published, yesterday is flushed
/// hot, and today stays live. The active pull request admits on every day and its two newest
/// generations tie on `observed_at`; the inactive one admitted only on the
/// three oldest days. Each read's answer is checked against the seed, then
/// its Oracle counters and its `EXPLAIN ANALYZE` plan are printed as the
/// scan evidence.
///
/// # Panics
///
/// Panics when a read returns other rows than the seed implies.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn sorted_limits_read_the_newest_rows_of_multi_day_history() {
    Box::pin(prove_sorted_limits())
        .await
        .expect("sorted LIMIT reads return the newest rows");
}

/// One pull request generation as the seed wrote it.
#[derive(Debug, Clone)]
struct Seeded {
    /// Host, repository id and number.
    pull: (&'static str, String, i64),
    /// The admission's identity.
    generation: String,
    /// Its observation time.
    observed_at: DateTime<Utc>,
}

/// Drives [`sorted_limits_read_the_newest_rows_of_multi_day_history`].
///
/// # Errors
///
/// Returns a cluster, provisioning, write, compaction or query error, or an
/// error naming the read whose rows differ from the seed.
async fn prove_sorted_limits() -> Result<(), JourneyError> {
    let cluster = WyrdTestCluster::start_spec_with_forge_config_and_completion_observer(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
        ForgeConfig::default(),
        false,
        true,
    )
    .await?;
    let promotion = cluster
        .commit_uncertainty_catalog()
        .ok_or("the pod wraps its Forge catalog in the commit seam")?;
    let server = cluster
        .server(0)
        .ok_or("the one-pod cluster runs one server")?;
    let tenant = cluster.data_tenant_id();
    for (namespace, name) in [
        ("github", "pull_request_reviews"),
        ("verification", "executions"),
        ("verification", "execution_history"),
    ] {
        server
            .ensure_builtin_table_for_test(tenant, namespace, name)
            .await?;
    }
    let seed = VerificationFixture::provision(server.state(), tenant).await?;
    let (subject, _) = seed.service("sorted-limit-subject").await?;
    let verifier_uid = seed.drift_verifier("sorted-limit-verifier").await?;
    let card = |kind: &str, name: &str, uid: &CardUid| -> Result<CardRef, JourneyError> {
        Ok(format!("{kind}/{name}@1.0.0#{uid}").parse()?)
    };
    let writer = SeedWriter {
        server,
        tenant,
        repository: card("Repository", "sorted-limit-subject", &subject)?,
        verifier: card("Verifier", "sorted-limit-verifier", &verifier_uid)?,
        verifier_uid,
        subject,
        system: PrincipalId::new(seed.system_principal()),
        active_binding: BindingId::new_v7(),
    };

    let now = Utc::now();
    let midnight = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .ok_or("midnight exists")?
        .and_utc();
    let mut generations = Vec::new();
    let mut active_results = Vec::new();
    let written = Instant::now();
    for day in (0..DAYS).rev() {
        let start = midnight - chrono::Duration::days(day);
        // Today's rows end before now, so every one is observed in the past.
        let span = if day == 0 {
            (now - start).max(chrono::Duration::minutes(10))
        } else {
            chrono::Duration::days(1)
        };
        let (day_generations, day_results) = writer.write_day(day, start, span).await?;
        generations.extend(day_generations);
        active_results.extend(day_results);
        if day >= 1 {
            server.flush_bifrost().await?;
        }
        if day == 2 {
            for table in ["pull_request_reviews", "executions", "execution_history"] {
                let (_, hot) = file_tier_counts(&cluster, tenant, table).await?;
                compact_sealed_batch(&cluster, tenant, table, hot).await?;
            }
            // Yesterday's files stay hot: no later promotion commits.
            promotion.pause_before_commit();
        }
    }
    println!(
        "seed: {} generations, {} active results, written in {:?}",
        generations.len(),
        active_results.len(),
        written.elapsed()
    );
    cluster.refresh_oracle_snapshots().await?;
    for table in ["pull_request_reviews", "executions", "execution_history"] {
        let (published, hot) = file_tier_counts(&cluster, tenant, table).await?;
        println!("tiers {table}: published inputs {published}, hot files {hot}");
    }

    let reader = client(server, "sorted-limit-reader").await?;
    let lower = midnight - chrono::Duration::days(DAYS + 30);
    let upper = now + chrono::Duration::minutes(1);
    let at = |instant: DateTime<Utc>| instant.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    for (label, number) in [("active", ACTIVE), ("inactive", INACTIVE)] {
        let mut expected: Vec<&Seeded> = generations
            .iter()
            .filter(|seeded| seeded.pull == (HOST, REPOSITORY.to_owned(), number))
            .collect();
        expected.sort_by(|left, right| {
            (right.observed_at, &right.generation).cmp(&(left.observed_at, &left.generation))
        });
        let newest = expected.first().ok_or("the pull request has generations")?;
        let sql = format!(
            "SELECT generation, observed_at FROM bifrost.github.pull_request_reviews \
             WHERE host = '{HOST}' AND repository_id = '{REPOSITORY}' AND pr_number = {number} \
             AND observed_at >= TIMESTAMP '{}' AND observed_at < TIMESTAMP '{}' \
             ORDER BY observed_at DESC, generation DESC LIMIT 1",
            at(lower),
            at(upper)
        );
        let rows = measured(&cluster, &reader, &format!("latest {label}"), &sql).await?;
        if rows.first().map(|row| row[0].as_str()) != Some(newest.generation.as_str()) {
            return Err(format!(
                "latest {label}: expected generation {} observed {}, read {rows:?}",
                newest.generation, newest.observed_at
            )
            .into());
        }
    }

    active_results.sort_by(|left: &(DateTime<Utc>, String), right| right.cmp(left));
    // The two newest results tie on `ended_at`, so the 30 are compared as a set.
    let mut newest: Vec<&str> = active_results
        .iter()
        .take(30)
        .map(|(_, execution)| execution.as_str())
        .collect();
    newest.sort_unstable();
    let binding = writer.active_binding;
    let results = format!(
        "SELECT execution_id, ended_at FROM bifrost.verification.executions \
         WHERE result_id IS NOT NULL AND binding_id = '{binding}' AND ended_at <= TIMESTAMP '{}' \
         ORDER BY ended_at DESC LIMIT 30",
        at(upper)
    );
    let drift_rows = format!(
        "SELECT r.execution_id, r.ended_at, r.window_start, r.window_end, to_json(o.output) AS output \
         FROM bifrost.verification.executions r JOIN bifrost.verification.execution_history o \
         ON o.result_id = r.result_id AND o.kind = 'output' \
         WHERE r.binding_id = '{binding}' AND r.ended_at <= TIMESTAMP '{}' \
         ORDER BY r.ended_at DESC LIMIT 30",
        at(upper)
    );
    for (label, sql) in [("results", results), ("drift rows", drift_rows)] {
        let rows = measured(&cluster, &reader, label, &sql).await?;
        let mut read: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
        read.sort_unstable();
        if read != newest {
            return Err(format!("{label}: expected {newest:?}, read {read:?}").into());
        }
    }
    let plain = measured(
        &cluster,
        &reader,
        "plain limit",
        "SELECT generation FROM bifrost.github.pull_request_reviews LIMIT 5",
    )
    .await?;
    if plain.len() != 5 {
        return Err(format!("plain limit: expected 5 rows, read {plain:?}").into());
    }
    promotion.release_paused_before_commit();
    cluster.shutdown().await?;
    Ok(())
}

/// Runs `sql` once for its rows, then again, printing the Oracle work each
/// run does under `label`, then as `EXPLAIN ANALYZE` to print its executed
/// plan.
///
/// The first run reads every footer it needs from storage, so its
/// `bifrost_footer_cache_misses_total` is the footers the query loads.
///
/// # Errors
///
/// Returns a query or telemetry error.
async fn measured(
    cluster: &WyrdTestCluster,
    reader: &WyrdClient,
    label: &str,
    sql: &str,
) -> Result<Vec<Vec<String>>, JourneyError> {
    let telemetry = cluster.telemetry();
    let checkpoint = telemetry.checkpoint()?;
    let started = Instant::now();
    let rows = rows_of(reader, sql).await?;
    let elapsed = started.elapsed();
    let delta = telemetry.delta_since(&checkpoint)?;
    println!(
        "first {label}: elapsed {elapsed:?} {}",
        delta.evidence(SCAN_FAMILIES)
    );
    let checkpoint = telemetry.checkpoint()?;
    let started = Instant::now();
    rows_of(reader, sql).await?;
    let elapsed = started.elapsed();
    let delta = telemetry.delta_since(&checkpoint)?;
    println!(
        "scan {label}: elapsed {elapsed:?} {}",
        delta.evidence(SCAN_FAMILIES)
    );
    let plan = rows_of(reader, &format!("EXPLAIN ANALYZE {sql}")).await?;
    for row in plan {
        println!("plan {label}: {}", row.join(" | "));
    }
    Ok(rows)
}

/// Every row `sql` returns, each value rendered as text.
///
/// # Errors
///
/// Returns the query error.
async fn rows_of(reader: &WyrdClient, sql: &str) -> Result<Vec<Vec<String>>, JourneyError> {
    let mut stream = wyrd_client::Bifrost::query_only(reader)
        .query(&BifrostQueryRequest {
            sql: sql.to_owned(),
            deadline_ms: Some(60_000),
            params: Vec::new(),
            profile: false,
            row_limit: None,
        })
        .await?;
    let mut rows = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        rows.extend(render_rows(&batch)?);
    }
    Ok(rows)
}

/// The identities every seeded row repeats, and the server whose Scribe the
/// production outbox writes to.
struct SeedWriter<'a> {
    /// The mixed node hosting Scribe and Oracle.
    server: &'a WyrdTestServer,
    /// Tenant every row belongs to.
    tenant: DataTenantId,
    /// The Repository policy every generation selects.
    repository: CardRef,
    /// The Verifier every member and result names.
    verifier: CardRef,
    /// Its UID.
    verifier_uid: CardUid,
    /// The verified subject of every result.
    subject: CardUid,
    /// The SYSTEM writer every row is attributed to.
    system: PrincipalId,
    /// The binding every active pull request result shares.
    active_binding: BindingId,
}

impl SeedWriter<'_> {
    /// Writes day `day`'s generations and results, observed evenly over
    /// `span` from `start`, through one production outbox, and waits until
    /// Scribe acknowledged every one; returns the generations and the active
    /// results' end times and executions.
    ///
    /// # Errors
    ///
    /// Returns a row, payload or outcome error, or an error when the outbox
    /// loses a write.
    async fn write_day(
        &self,
        day: i64,
        start: DateTime<Utc>,
        span: chrono::Duration,
    ) -> Result<(Vec<Seeded>, Vec<(DateTime<Utc>, String)>), JourneyError> {
        let scribe = self
            .server
            .bifrost_scribe()
            .ok_or("the mixed node owns no Scribe")?;
        let outbox = ScribeSink::local_outbox(
            scribe,
            Some(self.server.pg_fixture().wyrd_postgres().clone()),
        );
        let mut pulls: Vec<(&'static str, String, i64)> = Vec::new();
        for _ in 0..ACTIVE_PER_DAY {
            pulls.push((HOST, REPOSITORY.to_owned(), ACTIVE));
            if day >= DAYS - 3 {
                pulls.push((HOST, REPOSITORY.to_owned(), INACTIVE));
            }
        }
        for index in 0..UNRELATED_PER_DAY {
            pulls.push(match index % 4 {
                // The same number and repository id on another host.
                0 => ("ghe.example.com", REPOSITORY.to_owned(), ACTIVE),
                // The same number in other repositories.
                1 => (HOST, format!("{}", 5_000 + index % 50), ACTIVE),
                _ => (HOST, format!("{}", 5_000 + index % 50), 1 + index % 20),
            });
        }
        let step = span / i32::try_from(pulls.len()).map_err(|_| "too many rows")?;
        let mut generations = Vec::with_capacity(pulls.len());
        let mut results = Vec::new();
        let mut previous: Option<DateTime<Utc>> = None;
        for (index, pull) in pulls.into_iter().enumerate() {
            let offset = i32::try_from(index).map_err(|_| "too many rows")?;
            let active = pull.0 == HOST && pull.1 == REPOSITORY && pull.2 == ACTIVE;
            let mut observed_at = start + step * offset;
            // The active pull request's two newest generations tie.
            if day == 0
                && active
                && index + 1 == usize::try_from(ACTIVE_PER_DAY).map_err(|_| "too many rows")?
                && let Some(previous) = previous
            {
                observed_at = previous;
            }
            let execution = execution_at(observed_at);
            let generation = uuid::Uuid::now_v7().to_string();
            let execution_text = execution.to_string();
            let rows = PullRequestReview {
                host: pull.0,
                repository_id: &pull.1,
                pr_number: pull.2,
                head_sha: "0d7c1aa",
                title: "Change",
                full_name: "acme/api",
                admission_cause: "opened",
                generation: generation.clone(),
                observed_at_micros: observed_at.timestamp_micros(),
                repository: &self.repository,
                request_key: None,
                delivery_id: Some("delivery"),
                members: vec![FrozenMember {
                    execution_id: execution_text.clone(),
                    verifier: &self.verifier,
                    disposition: AdmissionDisposition::Reserved,
                    refusal: None,
                }],
            }
            .rows()?;
            for row in rows {
                outbox.stage(
                    self.tenant,
                    ScribeWrite::Fenced {
                        table: ScribeTable::PullRequestReviews,
                        batch: execution.as_uuid(),
                        row,
                        attribution: Attribution::direct(self.system),
                        activity: None,
                        acked: std::sync::Mutex::new(None),
                    },
                );
            }
            if active {
                let ended =
                    self.stage_result(&outbox, execution, self.active_binding, observed_at)?;
                results.push((ended, execution_text));
                previous = Some(observed_at);
            }
            generations.push(Seeded {
                pull: (pull.0, pull.1.clone(), pull.2),
                generation,
                observed_at,
            });
        }
        for index in 0..UNRELATED_RESULTS_PER_DAY {
            let offset = i32::try_from(index).map_err(|_| "too many rows")?;
            let admitted = start + (span / 200) * offset;
            self.stage_result(
                &outbox,
                execution_at(admitted),
                BindingId::new_v7(),
                admitted,
            )?;
        }
        let lost = outbox
            .shutdown(std::time::Instant::now() + Duration::from_mins(5))
            .await;
        if lost != 0 {
            return Err(format!("day {day}: {lost} staged writes were never written").into());
        }
        Ok((generations, results))
    }

    /// Stages the whole history of `execution`, admitted under `binding` at
    /// `admitted` and passed half a minute later; returns when it ended.
    ///
    /// # Errors
    ///
    /// Returns the outcome or payload error.
    fn stage_result(
        &self,
        outbox: &Arc<wyrd_server_outbox::scribe_outbox::ScribeOutbox>,
        execution: ExecutionId,
        binding: BindingId,
        admitted: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, JourneyError> {
        let outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Passed,
            requirements: vec![ExecutedRequirement {
                result: RequirementResult {
                    id: TaskId::new("review")?,
                    step: None,
                    item_index: None,
                    iteration_index: None,
                    statement: "The change is reviewed.".to_owned(),
                    outcome: RequirementOutcome::Passed,
                    reason: "seeded".to_owned(),
                    actual: None,
                    citations: Vec::new(),
                    rejected_citations: Vec::new(),
                    data: None,
                    detail: None,
                },
                check: serde_json::from_value::<Check>(json!({
                    "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": true
                }))?,
                provenance: None,
                tool_calls: Vec::new(),
            }],
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        let ended = admitted + chrono::Duration::seconds(30);
        let rows = RecordedExecution::new(
            self.tenant,
            ResultRun {
                run_id: None,
                verifier_uid: &self.verifier_uid,
                verifier_version: "1.0.0",
                card_uid: &self.subject,
                subject: None,
                owner_card_uid: Some(&self.subject),
                group_id: None,
                deployment_environment: None,
                binding_id: Some(binding),
                trigger: None,
                window: None,
            },
            admitted,
        )
        .identified(execution)
        .completed(
            VerificationResultId::new_v7(),
            (ended - chrono::Duration::seconds(5), ended),
            &outcome,
        );
        outbox.stage(
            self.tenant,
            recorded(rows, Attribution::direct(self.system)),
        );
        Ok(ended)
    }
}
