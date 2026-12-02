//! Real-server CLI journey for saved analytics.
//!
//! An engineer saves a query and a chart pinning it with `wyrd analytics
//! create`, revises the query, is refused a stale save, reads an exact
//! revision, runs the chart, then archives the query; a caller without query
//! access is refused a save with its stable code.

/// Real-server and PostgreSQL cases, placed for the `pg-servers` test group.
mod pg_tests {
    use std::path::{Path, PathBuf};
    use std::process::Output;

    use secrecy::ExposeSecret as _;
    use serde_json::{Value, json};
    use wyrd_testing::WyrdTestServer;

    use crate::principal_journey::run_cli_with_env;

    /// One aggregate read of a built-in table returning columns `t` and `n`.
    const SQL: &str = "SELECT max(wyrd_ingested_at) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.drift.observations";

    /// Run `wyrd analytics <arguments>` with the server from
    /// `WYRD_SERVER_URL` and `key` from `WYRD_API_KEY`.
    ///
    /// # Panics
    /// Panics when the CLI cannot run or its subprocess cannot join.
    async fn analytics(arguments: &[&str], base: &str, key: &str) -> Output {
        let arguments: Vec<String> = std::iter::once("analytics")
            .chain(arguments.iter().copied())
            .map(ToOwned::to_owned)
            .collect();
        let (base, key) = (base.to_owned(), key.to_owned());
        tokio::task::spawn_blocking(move || {
            let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
            run_cli_with_env(
                &arguments,
                &[("WYRD_SERVER_URL", &base), ("WYRD_API_KEY", &key)],
            )
        })
        .await
        .expect("CLI subprocess joins")
    }

    /// Write `body` as a JSON request file named `name` under `dir`.
    ///
    /// # Panics
    /// Panics when the file cannot be written.
    fn body(dir: &Path, name: &str, body: &Value) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body.to_string()).expect("body writes");
        path
    }

    /// A query definition binding `$1` to the integer variable `n`.
    fn query(sql: &str) -> Value {
        json!({ "kind": "query", "spec": { "sql": sql, "parameters": [
            { "binding": "variable", "name": "n", "value_type": "integer", "default": 7 }
        ] } })
    }

    /// Fail unless `output` succeeded, and return its JSON stdout.
    ///
    /// # Panics
    /// Panics when the command failed or printed no JSON.
    fn json(what: &str, output: &Output) -> Value {
        assert!(
            output.status.success(),
            "{what} failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("the command prints JSON")
    }

    /// Fail unless `output` failed with the stable error `code`.
    ///
    /// # Panics
    /// Panics when the command succeeded or failed with another code.
    fn failed_with(what: &str, output: &Output, code: &str) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(code),
            "{what} must fail with {code}: stderr={stderr}"
        );
    }

    /// An engineer saves, revises, reads, pages, runs and archives analytics
    /// through the shipped binary; a stale save, a foreign cursor and a
    /// caller without query access are refused with their stable codes.
    ///
    /// # Panics
    /// Panics when a command fails, prints an unexpected view, or is not
    /// refused with its stable code.
    #[tokio::test]
    async fn engineer_saves_and_runs_analytics_through_the_cli() {
        let server = WyrdTestServer::start_bound()
            .await
            .expect("test server starts");
        let base = server.base_url().expect("bound").to_owned();
        let key = |bootstrap: wyrd_testing::Bootstrap| {
            bootstrap
                .api_key()
                .expect("a machine principal")
                .expose_secret()
                .to_owned()
        };
        let editor = key(server
            .bootstrap_service("cli-sa-editor", &["editor"])
            .await
            .expect("editor bootstraps"));
        let outsider = key(server
            .bootstrap_service("cli-sa-outsider", &[])
            .await
            .expect("outsider bootstraps"));
        let dir = tempfile::tempdir().expect("tempdir");
        let create = body(
            dir.path(),
            "query.json",
            &json!({ "title": "requests", "definition": query(SQL) }),
        );
        let create = create.to_str().expect("UTF-8 path");

        let saved = json(
            "create",
            &analytics(&["create", "--body-file", create], &base, &editor).await,
        );
        let id = saved["summary"]["id"].as_str().expect("id").to_owned();
        let chart = body(
            dir.path(),
            "chart.json",
            &json!({ "title": "requests chart", "definition": { "kind": "chart", "spec": {
                "visualization": { "type": "timeseries", "x": "t", "y": ["n"] },
                "query": { "saved": { "id": id, "revision": 1 } } } } }),
        );
        let chart = json(
            "create chart",
            &analytics(
                &["create", "--body-file", chart.to_str().expect("UTF-8")],
                &base,
                &editor,
            )
            .await,
        );

        let revise = |title: &str, sql: &str| json!({ "base_revision": 1, "title": title, "definition": query(sql) });
        let revised = body(dir.path(), "v2.json", &revise("v2", &format!("{SQL} + 1")));
        let revised = json(
            "update",
            &analytics(
                &[
                    "update",
                    "--id",
                    &id,
                    "--body-file",
                    revised.to_str().expect("UTF-8"),
                ],
                &base,
                &editor,
            )
            .await,
        );
        assert_eq!(revised["revision"], 2);
        let stale = body(dir.path(), "stale.json", &revise("lost", SQL));
        failed_with(
            "a stale update",
            &analytics(
                &[
                    "update",
                    "--id",
                    &id,
                    "--body-file",
                    stale.to_str().expect("UTF-8"),
                ],
                &base,
                &editor,
            )
            .await,
            "WYRD_ANALYTICS_409_REVISION_CONFLICT",
        );
        let first = json(
            "get revision 1",
            &analytics(&["get", "--id", &id, "--revision", "1"], &base, &editor).await,
        );
        assert_eq!(first["title"], "requests");
        let revisions = json(
            "revisions",
            &analytics(&["revisions", "--id", &id], &base, &editor).await,
        );
        assert_eq!(revisions["revisions"].as_array().map(Vec::len), Some(2));
        assert!(revisions.get("next_cursor").is_none(), "{revisions}");
        let references = json(
            "references",
            &analytics(&["references", "--id", &id], &base, &editor).await,
        );
        assert_eq!(
            references["references"][0]["from"]["id"],
            chart["summary"]["id"]
        );
        assert_eq!(references["hidden"], 0);
        assert!(references.get("next_cursor").is_none(), "{references}");
        for verb in ["revisions", "references"] {
            failed_with(
                "a cursor no page returned",
                &analytics(&[verb, "--id", &id, "--after", "nope"], &base, &editor).await,
                "WYRD_SPEC_400_VALIDATION",
            );
        }

        let run = body(
            dir.path(),
            "run.json",
            &json!({ "target": { "asset": { "id": chart["summary"]["id"], "revision": 1 } } }),
        );
        let ran = json(
            "run",
            &analytics(
                &["run", "--body-file", run.to_str().expect("UTF-8")],
                &base,
                &editor,
            )
            .await,
        );
        assert_eq!(ran["outcome"]["state"], "populated", "{ran}");
        let board = body(
            dir.path(),
            "board.json",
            &json!({ "definition": { "default_range": { "last": "6h" }, "panels": [{
                "id": "requests", "layout": { "x": 0, "y": 0, "w": 6, "h": 4 },
                "chart": { "saved": { "id": chart["summary"]["id"], "revision": 1 } } }] } }),
        );
        let board_ran = json(
            "run-dashboard-definition",
            &analytics(
                &[
                    "run-dashboard-definition",
                    "--body-file",
                    board.to_str().expect("UTF-8"),
                ],
                &base,
                &editor,
            )
            .await,
        );
        assert!(board_ran.get("dashboard").is_none(), "{board_ran}");
        assert_eq!(
            board_ran["panels"][0]["outcome"]["result"]["rows"], ran["outcome"]["result"]["rows"],
            "{board_ran}"
        );

        let archived = json(
            "archive",
            &analytics(&["archive", "--id", &id], &base, &editor).await,
        );
        assert!(archived["archived_at"].is_string(), "{archived}");
        let listed = json(
            "list archived",
            &analytics(&["list", "--include-archived"], &base, &editor).await,
        );
        assert_eq!(listed["assets"].as_array().map(Vec::len), Some(2));
        let live = json("list", &analytics(&["list"], &base, &editor).await);
        assert_eq!(live["assets"].as_array().map(Vec::len), Some(1));

        failed_with(
            "an outsider's save",
            &analytics(&["create", "--body-file", create], &base, &outsider).await,
            "WYRD_PERMISSION_403_DENIED_RBAC",
        );
        failed_with(
            "an outsider's read",
            &analytics(&["get", "--id", &id], &base, &outsider).await,
            "WYRD_ANALYTICS_404_ASSET_NOT_FOUND",
        );
    }
}
