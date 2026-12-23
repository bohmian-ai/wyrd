//! Real-server CLI journey for tenant table expiration policies.
//!
//! A tenant administrator lists expirable tables, sets a horizon in days and
//! then calendar months, reads it back and clears it through the shipped
//! `wyrd expiration` verbs, then sets the tenant default retention, which a
//! table without a rule inherits and an explicit retain overrides, and which
//! advances the tenant policy revision. A principal without tenant-admin
//! authority and a retained table are refused with their stable codes, and
//! the policy stays as the administrator left it.

/// Real-server and PostgreSQL cases, placed for the `pg-servers` test group.
mod pg_tests {
    use std::process::Output;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use secrecy::ExposeSecret as _;
    use serde_json::{Value, json};
    use wyrd_testing::WyrdTestServer;

    use crate::principal_journey::run_cli_with_env;

    /// Run `wyrd expiration <arguments>` with the server from
    /// `WYRD_SERVER_URL` and `key` from `WYRD_API_KEY`.
    ///
    /// # Panics
    /// Panics when the CLI cannot run or its subprocess cannot join.
    async fn expiration(arguments: &[&str], base: &str, key: &str) -> Output {
        let mut arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
        arguments.insert(0, "expiration".to_owned());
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

    /// Bootstrap Service `name` holding `roles` and return its API key.
    ///
    /// # Panics
    /// Panics when the principal cannot be bootstrapped or holds no API key.
    async fn key(server: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
        server
            .bootstrap_service(name, roles)
            .await
            .expect("principal bootstraps")
            .api_key()
            .expect("a machine principal")
            .expose_secret()
            .to_owned()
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

    /// An administrator sets, reads, changes and clears a dataset's horizon
    /// through the CLI; refusals carry their stable codes and change nothing.
    ///
    /// # Panics
    /// Panics when a command fails, prints an unexpected view, or is not
    /// refused with its stable code.
    #[tokio::test]
    async fn tenant_admin_manages_expiration_through_the_cli() {
        let server = WyrdTestServer::start_bound()
            .await
            .expect("test server starts");
        let base = server.base_url().expect("bound").to_owned();
        let admin = key(&server, "expiration_cli_admin", &["admin"]).await;
        let viewer = key(&server, "expiration_cli_viewer", &["viewer"]).await;
        let user = server
            .bootstrap_user("expiration_cli_registrar", &["admin"])
            .await
            .expect("registrar bootstraps");
        let name = format!("cli_events_{}", uuid::Uuid::now_v7().simple());
        let registered = server
            .oneshot_authenticated(
                user.jwt().expect("a user carries a token"),
                Request::builder()
                    .method("POST")
                    .uri("/v1/tenants/test-tenant-1/bifrost/tables")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "namespace": "bifrost.datasets",
                            "name": name,
                            "fields": [{ "name": "value", "data_type": "Int64" }],
                        })
                        .to_string(),
                    ))
                    .expect("request builds"),
            )
            .await
            .expect("register request");
        assert_eq!(registered.status(), StatusCode::OK, "the dataset registers");
        let table = format!("bifrost.datasets.{name}");

        let listed = json("list", &expiration(&["list"], &base, &admin).await);
        let row = listed["tables"]
            .as_array()
            .and_then(|tables| tables.iter().find(|row| row["name"] == name.as_str()))
            .expect("the dataset is listed");
        assert_eq!(
            (row["policy"].clone(), row["effective"].clone()),
            (Value::Null, Value::Null)
        );
        let first = json(
            "list --limit 1",
            &expiration(&["list", "--limit", "1"], &base, &admin).await,
        );
        assert_eq!(first["tables"].as_array().map(Vec::len), Some(1));
        let cursor = first["next_cursor"]
            .as_str()
            .expect("more tables follow the first");
        let second = json(
            "list --cursor",
            &expiration(&["list", "--limit", "1", "--cursor", cursor], &base, &admin).await,
        );
        assert_ne!(
            second["tables"][0], first["tables"][0],
            "the cursor resumes after the first page"
        );

        let days = json(
            "set --days",
            &expiration(&["set", "--table", &table, "--days", "30"], &base, &admin).await,
        );
        assert_eq!(days["effective"], json!({ "amount": 30, "unit": "days" }));
        let months = json(
            "set --months",
            &expiration(&["set", "--table", &table, "--months", "13"], &base, &admin).await,
        );
        assert_eq!(
            months["policy"]["horizon"],
            json!({ "amount": 13, "unit": "months" })
        );

        failed_with(
            "a viewer's set",
            &expiration(&["set", "--table", &table, "--days", "1"], &base, &viewer).await,
            "WYRD_PERMISSION_403_DENIED_RBAC",
        );
        failed_with(
            "a viewer's clear",
            &expiration(&["clear", "--table", &table], &base, &viewer).await,
            "WYRD_PERMISSION_403_DENIED_RBAC",
        );
        failed_with(
            "a retained table",
            &expiration(
                &["set", "--table", "bifrost.traces.spans", "--days", "1"],
                &base,
                &admin,
            )
            .await,
            "WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED",
        );
        failed_with(
            "an unknown table",
            &expiration(
                &["get", "--table", "bifrost.datasets.not_registered"],
                &base,
                &admin,
            )
            .await,
            "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND",
        );
        let unchanged = json(
            "get",
            &expiration(&["get", "--table", &table], &base, &admin).await,
        );
        assert_eq!(
            unchanged["policy"], months["policy"],
            "refusals change nothing"
        );

        let cleared = json(
            "clear",
            &expiration(&["clear", "--table", &table], &base, &admin).await,
        );
        assert_eq!(
            (cleared["policy"].clone(), cleared["effective"].clone()),
            (Value::Null, Value::Null)
        );

        let ninety = json!({ "amount": 90, "unit": "days" });
        let before = revision(&server, user.jwt().expect("a user carries a token")).await;
        let default = json(
            "set-default --days",
            &expiration(&["set-default", "--days", "90"], &base, &admin).await,
        );
        assert_eq!(default["horizon"], ninety);
        assert_ne!(
            revision(&server, user.jwt().expect("a user carries a token")).await,
            before,
            "a default write advances the tenant policy revision"
        );
        let inherited = json(
            "get",
            &expiration(&["get", "--table", &table], &base, &admin).await,
        );
        assert_eq!(
            (
                inherited["tenant_default"].clone(),
                inherited["effective"].clone()
            ),
            (ninety.clone(), ninety.clone()),
            "a table without a rule inherits the tenant default"
        );
        let retained = json(
            "set --retain",
            &expiration(&["set", "--table", &table, "--retain"], &base, &admin).await,
        );
        assert_eq!(
            (
                retained["policy"]["horizon"].clone(),
                retained["effective"].clone()
            ),
            (Value::Null, Value::Null),
            "an explicit retain overrides the tenant default"
        );
        failed_with(
            "a viewer's set-default",
            &expiration(&["set-default", "--clear"], &base, &viewer).await,
            "WYRD_PERMISSION_403_DENIED_RBAC",
        );
        assert_eq!(
            json(
                "get-default",
                &expiration(&["get-default"], &base, &admin).await
            )["horizon"],
            ninety,
            "the viewer's refusal changed nothing"
        );
        let removed = json(
            "set-default --clear",
            &expiration(&["set-default", "--clear"], &base, &admin).await,
        );
        assert_eq!(removed["horizon"], Value::Null);
        server.shutdown().await.expect("server stops");
    }

    /// The tenant policy revision `jwt`'s tenant reads now.
    ///
    /// # Panics
    /// Panics when the read fails or carries no revision.
    async fn revision(server: &WyrdTestServer, jwt: &str) -> Value {
        let response = server
            .oneshot_authenticated(
                jwt,
                Request::builder()
                    .uri("/v1/tenants/test-tenant-1/tenant/policy")
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("policy request");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the admin reads the policy"
        );
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("policy body");
        serde_json::from_slice::<Value>(&body).expect("policy JSON")["revision"].clone()
    }
}
