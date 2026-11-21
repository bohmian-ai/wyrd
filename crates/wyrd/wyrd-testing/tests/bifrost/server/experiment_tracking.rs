//! Experiment tracking over plain HTTP: the typed request documents and
//! stable errors a caller without an SDK depends on.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use wyrd_testing::WyrdTestServer;

use super::query::ServerJourneyError;

/// How long a read may take to show records the server accepted.
const VISIBLE: Duration = Duration::from_secs(60);

/// Send one tracking request as `token` and return its status and JSON body.
///
/// `path` is relative to the Run collection; a `body` makes it a POST.
///
/// # Errors
/// Returns the request, router, or body-decoding failure.
async fn call(
    server: &WyrdTestServer,
    token: Option<&str>,
    path: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, Value), ServerJourneyError> {
    let request = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(format!("/v1/experiments/runs{path}"))
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))?;
    let response = match token {
        Some(token) => server.oneshot_authenticated(token, request).await?,
        None => server.oneshot(request).await?,
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

/// Start a trial of `http-ranking` as `token`, record `auc` as its score,
/// end it when `finish`, and return its Run id. `mark` makes its retry
/// identities distinct.
///
/// # Errors
/// Returns the request failure or a response without a Run id.
async fn trial(
    server: &WyrdTestServer,
    token: &str,
    mark: char,
    auc: f64,
    finish: bool,
) -> Result<String, ServerJourneyError> {
    let key = |step: u8| format!("01a1fc00-0000-7000-8000-00000000{mark}{mark}0{step}");
    let start = json!({"idempotency_key": key(1), "experiment": "http-ranking"});
    let (_, started) = call(server, Some(token), "", Some(&start)).await?;
    let run_id = started["run_id"].as_str().ok_or("a Run id")?.to_owned();
    let batch = json!({
        "idempotency_key": key(2),
        "metrics": [{"name": "auc", "value": auc, "step": 1, "timestamp": "2026-11-20T00:00:00Z"}],
    });
    let (status, accepted) = call(
        server,
        Some(token),
        &format!("/{run_id}/records"),
        Some(&batch),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    if finish {
        let end = json!({"idempotency_key": key(3), "status": "finished"});
        let (status, ended) =
            call(server, Some(token), &format!("/{run_id}/end"), Some(&end)).await?;
        assert_eq!(status, StatusCode::OK, "{ended}");
    }
    Ok(run_id)
}

/// A caller with only HTTP starts a trial, repeats a recording request,
/// ends the Run and reads it back: the repeated request records once,
/// other content under its retry identity conflicts, a caller without
/// a token or without write permission records nothing, ending again
/// succeeds only with the same status, and a ranked search pages the
/// complete trials one at a time.
///
/// # Errors
/// Returns the server, bootstrap, or request failure.
///
/// # Panics
/// Panics when a response differs from the story.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn a_plain_http_caller_records_and_reads_a_trial() -> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::start_bound().await?;
    let editor = server
        .bootstrap_user("http-tracking-editor", &["editor"])
        .await?;
    let viewer = server
        .bootstrap_user("http-tracking-viewer", &["viewer"])
        .await?;
    let editor = editor.jwt().ok_or("a user carries a token")?;
    let viewer = viewer.jwt().ok_or("a user carries a token")?;

    let start = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-0000000000a1",
        "experiment": "http-ranking",
        "run_name": "over-http",
    });
    let (status, _) = call(&server, None, "", Some(&start)).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, started) = call(&server, Some(editor), "", Some(&start)).await?;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run_id"].as_str().ok_or("a Run id")?.to_owned();
    let (_, again) = call(&server, Some(editor), "", Some(&start)).await?;
    assert_eq!(
        again["run_id"],
        run_id.as_str(),
        "a repeated start is the same Run"
    );

    // A request the contract does not describe is refused, not ignored.
    let mut unknown = start.clone();
    unknown["flush"] = json!(true);
    let (status, problem) = call(&server, Some(editor), "", Some(&unknown)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION");

    let mut batch = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-0000000000a2",
        "parameters": [{"name": "max_depth", "value": {"type": "int", "value": 8}}],
        "metrics": [{
            "name": "auc",
            "value": 0.9,
            "step": 1,
            "timestamp": "2026-11-20T00:00:00Z",
        }],
    });
    let records = format!("/{run_id}/records");
    let (status, problem) = call(&server, Some(viewer), &records, Some(&batch)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    for _ in 0..2 {
        let (status, accepted) = call(&server, Some(editor), &records, Some(&batch)).await?;
        assert_eq!(status, StatusCode::OK, "{accepted}");
    }
    batch["metrics"][0]["value"] = json!(0.1);
    let (status, problem) = call(&server, Some(editor), &records, Some(&batch)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(problem["code"], "WYRD_EXPERIMENT_409_REQUEST_CONFLICT");

    let end = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-0000000000a3",
        "status": "finished",
    });
    let (status, ended) =
        call(&server, Some(editor), &format!("/{run_id}/end"), Some(&end)).await?;
    assert_eq!(
        (status, &ended["status"]),
        (StatusCode::OK, &json!("finished"))
    );

    // The viewer reads the finished Run once its recording is complete: the
    // repeated and the refused request left exactly one sample.
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let (_, record) = call(&server, Some(viewer), &format!("/{run_id}"), None).await?;
        if record["recording"] == "complete" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Run never read back complete: {record}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (status, history) = call(
        &server,
        Some(viewer),
        &format!("/{run_id}/metrics/auc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{history}");
    let points = history["items"].as_array().ok_or("a page of points")?;
    assert_eq!(points.len(), 1, "{history}");
    assert_eq!(points[0]["value"], 0.9);

    let query = json!({
        "experiment": "http-ranking",
        "statuses": ["finished"],
        "include_pending": false,
        "metrics": [{"name": "auc", "op": "gt", "value": 0.5}],
    });
    let (status, found) = call(&server, Some(viewer), "/search", Some(&query)).await?;
    assert_eq!(status, StatusCode::OK, "{found}");
    let runs = found["items"].as_array().ok_or("a page of Runs")?;
    assert_eq!(runs.len(), 1, "{found}");
    assert_eq!(runs[0]["run_id"], run_id.as_str());

    // Ending again with the status the Run has succeeds; another conflicts.
    let ending = format!("/{run_id}/end");
    let mut again = end.clone();
    again["idempotency_key"] = json!("01a1fc00-0000-7000-8000-0000000000a4");
    let (status, replayed) = call(&server, Some(editor), &ending, Some(&again)).await?;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["ended_at"], ended["ended_at"]);
    again["status"] = json!("failed");
    let (status, problem) = call(&server, Some(editor), &ending, Some(&again)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(problem["code"], "WYRD_EXPERIMENT_409_STATUS_CONFLICT");

    // A weaker finished trial and a stronger one still running: ranked by
    // their latest score, only complete recordings page when pending ones
    // are excluded, one Run a page.
    let runner_up = trial(&server, editor, 'b', 0.6, true).await?;
    let unfinished = trial(&server, editor, 'c', 0.99, false).await?;
    let mut ranked = json!({
        "experiment": "http-ranking",
        "include_pending": false,
        "sort": {"by": "metric", "name": "auc", "direction": "desc"},
        "limit": 1,
    });
    let deadline = tokio::time::Instant::now() + VISIBLE;
    let mut pages = Vec::new();
    while pages != [run_id.as_str(), runner_up.as_str()] {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the complete trials never ranked: {pages:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        pages.clear();
        ranked["cursor"] = Value::Null;
        loop {
            let (status, page) = call(&server, Some(viewer), "/search", Some(&ranked)).await?;
            assert_eq!(status, StatusCode::OK, "{page}");
            let items = page["items"].as_array().ok_or("a page of Runs")?;
            assert!(items.len() <= 1, "{page}");
            pages.extend(
                items
                    .iter()
                    .filter_map(|run| run["run_id"].as_str().map(str::to_owned)),
            );
            match page.get("next_cursor") {
                Some(next) => ranked["cursor"] = next.clone(),
                None => break,
            }
        }
    }

    // Pending recordings included, the running trial ranks first; a cursor
    // continues only the search that returned it.
    ranked["cursor"] = Value::Null;
    ranked["include_pending"] = json!(true);
    let (_, first) = call(&server, Some(viewer), "/search", Some(&ranked)).await?;
    assert_eq!(first["items"][0]["run_id"], unfinished.as_str(), "{first}");
    ranked["cursor"] = first["next_cursor"].clone();
    ranked["include_pending"] = json!(false);
    let (status, problem) = call(&server, Some(viewer), "/search", Some(&ranked)).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(problem["details"]["field"], "cursor");

    server.shutdown().await?;
    Ok(())
}
