//! What one capability-discovery page costs a bound server, from
//! authentication through its answer.

use reqwest::StatusCode;
use serde_json::{Value, json};
use wyrd_testing::StatementCapture;

use crate::harness::Journey;

/// Reads one page of up to `limit` models as the journey's granted caller.
///
/// # Panics
/// Panics when the request fails or is refused.
async fn page(journey: &Journey, limit: usize) -> Value {
    let answer = journey
        .http
        .get(format!("{}/v1/gateway/capabilities", journey.base))
        .query(&[("limit", limit)])
        .header("x-wyrd-access-token", format!("Bearer {}", journey.caller))
        .send()
        .await
        .expect("page request sends");
    let status = answer.status();
    let body: Value = answer.json().await.expect("page is JSON");
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Lists `models` models served by the journey's upstream on a deployment the caller is granted and as many on
/// one it is not.
///
/// # Panics
/// Panics when a deployment is refused.
async fn deploy(journey: &Journey, models: usize) {
    let names: Vec<String> = (0..models).map(|n| format!("model-{n:02}")).collect();
    for name in ["denied", "openai"] {
        let document = json!({
            "name": name, "auth": "none", "models": names,
            "adapter": {"openai_compatible": {"base_url": format!("{}/v1", journey.upstream.uri())}},
        });
        journey
            .put(&format!("provider-deployments/{name}"), document)
            .await;
    }
}

/// A warm page reads memory only, authentication included, whether it judges
/// two models or a hundred. A changed inventory reaches the next pages through
/// the background reload, which no page waits on. Eight pages a restarted server answers at once share one
/// authority read and one snapshot read. No page reaches a supplier.
///
/// # Panics
/// Panics when a page fails, omits a model, repeats a read or reaches a
/// supplier.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn capability_pages_read_memory_from_authentication_to_answer() {
    let capture = StatementCapture::installed(&["request"]);
    let mut journey = Journey::start().await;
    let mut cold_statements = Vec::new();
    for models in [1, 50] {
        deploy(&journey, models).await;
        page(&journey, 100).await;
        assert!(
            !capture.take().is_empty(),
            "the capture sees whole requests"
        );
        let warm = page(&journey, 100).await;
        assert_eq!(warm["items"].as_array().map(Vec::len), Some(models));
        assert_eq!(capture.take(), Vec::new(), "warm: {models}");

        // Each of the two deployment writes notifies once. Pages neither wait
        // on the reload nor keep the older inventory once it has settled.
        let heard = journey.invalidations();
        deploy(&journey, models + 1).await;
        capture.take();
        page(&journey, 100).await;
        assert_eq!(capture.take(), Vec::new(), "reloading: {models}");
        journey.settled(heard + 2).await;
        let changed = page(&journey, 100).await;
        assert_eq!(changed["items"].as_array().map(Vec::len), Some(models + 1));
        assert_eq!(capture.take(), Vec::new(), "reloaded: {models}");

        journey = journey.restart().await;
        capture.take();
        let cold = futures_util::future::join_all((0..8).map(|_| page(&journey, 100))).await;
        assert!(cold.iter().all(|answer| *answer == changed));
        let mut ran: Vec<String> = capture.take().into_iter().map(|(_, sql)| sql).collect();
        let reads = |table: &str| ran.iter().filter(|sql| sql.contains(table)).count();
        assert_eq!(reads("auth_authorization_rev"), 1, "one authority read");
        assert_eq!(
            reads("gateway_provider_deployments"),
            1,
            "one snapshot read"
        );
        let queries = ran
            .iter()
            .filter(|sql| !["BEGIN", "COMMIT", "ROLLBACK"].contains(&sql.trim()));
        assert_eq!(queries.count(), 2, "and no other query: {ran:#?}");
        assert!(ran.len() <= 2 * 3, "each opens and ends once: {ran:#?}");
        ran.sort();
        cold_statements.push(ran);
    }
    assert_eq!(cold_statements[0], cold_statements[1], "at either size");
    let supplied = journey.upstream.received_requests().await;
    assert_eq!(supplied.map(|requests| requests.len()), Some(0));
}
