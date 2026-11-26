//! A tenant administrator writes rows of known logical size and reads them
//! back as exact daily and hourly usage through the public `wyrd_ai::usage`
//! handle; a caller without `usage:read` is refused.

use chrono::{DurationRound as _, TimeDelta, Utc};
use secrecy::ExposeSecret as _;
use serde::Serialize;
use serde_json::json;
use wyrd_ai::Bifrost;
use wyrd_ai::bifrost::{BifrostOptions, Correlation, TableConfig};
use wyrd_ai::usage::{Usage, UsageGranularity, UsageQuery, UsageReport, UsageSource};

use crate::support::Deployment;

/// The custom table the story writes.
const TABLE: &str = "bifrost.datasets.usage_rows";

/// Logical bytes of the three rows: three 8-byte integers and six UTF-8 bytes.
const BYTES: u64 = 3 * 8 + 6;

/// One [`TABLE`] row.
#[derive(Serialize)]
struct Row {
    /// An 8-byte integer.
    id: i64,
    /// Text counted at its UTF-8 length.
    label: &'static str,
}

/// `report`'s custom-data `(bytes, rows)` total.
fn custom(report: &UsageReport) -> (u64, u64) {
    report
        .totals
        .iter()
        .find(|total| total.source == UsageSource::CustomData)
        .map_or((0, 0), |total| (total.bytes, total.rows))
}

/// `report`'s custom-data buckets as `(start, bytes, rows)`.
fn custom_buckets(report: &UsageReport) -> Vec<(chrono::DateTime<Utc>, u64, u64)> {
    report
        .buckets
        .iter()
        .filter(|bucket| bucket.source == UsageSource::CustomData)
        .map(|bucket| (bucket.start, bucket.bytes, bucket.rows))
        .collect()
}

/// Rows written through the public SDK are reported once at their logical
/// size, in the UTC day and hour they were accepted in; the daily bucket is
/// the sum of its hours, and a caller without `usage:read` is refused.
///
/// # Panics
/// Panics when a total, a bucket, or the refusal differs from the story.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn written_rows_read_back_as_exact_daily_and_hourly_usage() {
    let deployment = Deployment::start().await;
    let admin = deployment.admin();
    let table = TableConfig::from_json_schema(
        TABLE,
        &json!({
            "type": "object",
            "properties": { "id": { "type": "integer" }, "label": { "type": "string" } },
            "required": ["id", "label"],
        }),
    )
    .expect("table declares");
    let writer = Bifrost::connect_with(
        &admin,
        BifrostOptions {
            table: Some(table),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("writer connects");
    writer.register().await.expect("table registers");
    let before = Utc::now();
    for (id, label) in [(1, "a"), (2, "bb"), (3, "ccc")] {
        writer
            .insert(
                serde_json::to_vec(&Row { id, label }).expect("row serializes"),
                Correlation::default(),
            )
            .expect("row inserts");
    }
    writer.shutdown().await.expect("writer drains");
    let after = Utc::now();
    deployment
        .server()
        .project_usage()
        .await
        .expect("usage is recorded");

    let usage = Usage::connect_with(&admin).await.expect("usage connects");
    let daily = usage
        .read(&UsageQuery {
            from: before - TimeDelta::days(1),
            to: after,
            granularity: UsageGranularity::Day,
        })
        .await
        .expect("the administrator reads daily usage");
    assert_eq!(custom(&daily), (BYTES, 3), "each row counts once");
    let day = |at: chrono::DateTime<Utc>| at.duration_trunc(TimeDelta::days(1)).expect("day");
    let [(start, bytes, rows)] = custom_buckets(&daily)[..] else {
        panic!("one daily bucket: {:?}", daily.buckets);
    };
    assert!(start == day(before) || start == day(after), "{start}");
    assert_eq!((bytes, rows), (BYTES, 3));
    assert_eq!(daily.granularity, UsageGranularity::Day);

    let hourly = usage
        .read(&UsageQuery {
            from: before - TimeDelta::hours(2),
            to: after,
            granularity: UsageGranularity::Hour,
        })
        .await
        .expect("the administrator reads hourly usage");
    let hours = custom_buckets(&hourly);
    let hour = |at: chrono::DateTime<Utc>| at.duration_trunc(TimeDelta::hours(1)).expect("hour");
    assert!(
        hours
            .iter()
            .all(|(start, ..)| *start == hour(before) || *start == hour(after)),
        "{hours:?}"
    );
    assert_eq!(
        hours.iter().map(|(_, bytes, _)| bytes).sum::<u64>(),
        BYTES,
        "the day is the sum of its hours"
    );
    assert_eq!(custom(&hourly), custom(&daily));
    assert_eq!(hourly.freshness.pending_summaries, 0);
    assert!(hourly.freshness.last_projected_at.is_some());

    let editor = deployment.client(
        &deployment
            .server()
            .bootstrap_service("usage_editor", &["editor"])
            .await
            .expect("editor bootstraps")
            .api_key()
            .map(|key| key.expose_secret().to_owned())
            .expect("a service has a key"),
    );
    let refused = Usage::connect_with(&editor)
        .await
        .expect("usage connects")
        .read(&UsageQuery {
            from: before - TimeDelta::hours(1),
            to: after,
            granularity: UsageGranularity::Hour,
        })
        .await
        .expect_err("an editor lacks usage:read");
    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    deployment.shutdown().await;
}
