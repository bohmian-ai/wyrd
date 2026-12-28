//! The published executions the Board's Verify journeys read.
//!
//! One Wyrd server whose queue selects progress, so Verify and SQL both read
//! published lifecycles. [`SERVICE`] has executions that still run, with
//! nothing but their lifecycle to show for it, and others that ended. A
//! sibling Service has one of each, in between. The reader is granted the
//! execution summary of the first alone. No runtime is running, so nothing
//! here moves.

use chrono::{Duration, Utc};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use vala_sql::queries::olap_catalog::ExecutionGrant;
use wyrd_client::WyrdClient;
use wyrd_client::environment::Environment;
use wyrd_spec::auth::{
    BindingSubject, CardPermissionScope, CreateUserRequest, PermissionScope, PrincipalKindTag,
    ScopedRoleAssignment, SecretBearer,
};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::CardName;
use wyrd_spec::verification::VerificationVerdict::{self, Failed, Passed};
use wyrd_testing::WyrdTestServer;
use wyrd_testing::verification::{ExecutionGrants, PublishedLifecycle, VerificationFixture};

/// The tenant the deployment serves.
const TENANT: &str = "test-tenant-1";
/// The one Service whose executions the reader may query.
const SERVICE: &str = "verify-reply";
/// The Service it may not.
const SIBLING: &str = "verify-withheld";
/// The username the reader signs in with.
const READER: &str = "verify-reader";

/// A server holding both Services' published executions.
pub(crate) struct BoardVerify {
    /// Wyrd, which runs no queued work.
    server: WyrdTestServer,
    /// Where the browser reaches Wyrd.
    origin: String,
    /// What the journeys need to find the executions.
    fixture: Value,
}

impl BoardVerify {
    /// Start the server, publish both Services' executions, and grant the
    /// reader, who signs in with `password`, the summary of the first.
    ///
    /// # Panics
    /// Panics when the server does not select progress, or startup, seeding,
    /// publication or a grant fails.
    pub(crate) async fn start(password: &str) -> Self {
        let http = super::identity_ui_e2e::free_addr();
        let grpc = super::identity_ui_e2e::free_addr();
        let origin = format!("http://{http}");
        let server = WyrdTestServer::builder()
            .with_selected_progress_for_test()
            .with_bind_addrs_for_test(http, grpc)
            .with_public_url_for_test(&origin)
            .start_bound()
            .await
            .expect("the Verify server starts");
        assert!(
            server.state().postgres.wyrd().selects_progress(),
            "the isolated queue is installed"
        );
        let tenant = server.data_tenant_id();
        for table in ["execution_history", "executions"] {
            server
                .ensure_builtin_table_for_test(tenant, "verification", table)
                .await
                .expect("the isolated table exists");
        }
        let admin = server
            .bootstrap_service_in_tenant(tenant, "board-verify-admin", &["admin"])
            .await
            .expect("administrator bootstraps");
        let mut fixture = Self::publish(&server).await;
        let fields = fixture.as_object_mut().expect("an object");
        fields.insert("server".to_owned(), json!(origin));
        fields.insert("tenantKey".to_owned(), json!(TENANT));
        fields.insert(
            "adminKey".to_owned(),
            json!(
                admin
                    .api_key()
                    .expect("a service has a key")
                    .expose_secret()
            ),
        );
        fields.insert("reader".to_owned(), json!(READER));
        fields.insert(
            "summary".to_owned(),
            Self::grant(&server, &origin, password).await,
        );
        Self {
            server,
            origin,
            fixture,
        }
    }

    /// Publish the executions of both Services and return their identities, and
    /// how the first Service's ended, newest first.
    ///
    /// # Panics
    /// Panics when seeding or publication fails.
    async fn publish(server: &WyrdTestServer) -> Value {
        let seed = VerificationFixture::provision(server.state(), server.data_tenant_id())
            .await
            .expect("tenant provisions");
        let (own, _) = seed.service(SERVICE).await.expect("the Service registers");
        let (sibling, _) = seed.service(SIBLING).await.expect("the sibling registers");
        let verifier = seed
            .drift_verifier("verify-latency")
            .await
            .expect("the Verifier registers");
        let now = Utc::now();
        let execution = |card, minutes, verdict: Option<VerificationVerdict>| {
            let admitted = now - Duration::minutes(minutes);
            let won = verdict.map(|verdict| (admitted + Duration::minutes(1), verdict, 1.0));
            PublishedLifecycle::new(&seed, (card, &verifier), None, admitted, won)
        };
        let own_running = [10, 20, 30].map(|minutes| execution(&own, minutes, None));
        let own_ended = [(12, Some(Passed)), (22, None), (32, Some(Failed))]
            .map(|(minutes, verdict)| (execution(&own, minutes, verdict), verdict));
        let hidden_running = execution(&sibling, 15, None);
        let hidden_ended = execution(&sibling, 25, Some(Passed));

        for running in own_running.iter().chain([&hidden_running]) {
            running.publish(PublishedLifecycle::RUNNING);
        }
        for ended in own_ended
            .iter()
            .map(|(ended, _)| ended)
            .chain([&hidden_ended])
        {
            ended.store_history().await;
            ended.publish(PublishedLifecycle::ENDED);
        }
        server.flush_bifrost().await.expect("Scribe flushes");

        let id = |published: &PublishedLifecycle<'_>| published.execution().to_string();
        let ended = own_ended.each_ref().map(|(ended, verdict)| {
            json!({
                "execution_id": id(ended),
                "status": if verdict.is_some() { "completed" } else { "cancelled" },
                "verdict": verdict,
                "result_id": ended.result(),
            })
        });
        json!({
            "running": own_running.each_ref().map(id),
            "ended": ended,
            "hidden": {
                "service": SIBLING,
                "cardUid": sibling,
                "running": id(&hidden_running),
                "ended": id(&hidden_ended),
            },
        })
    }

    /// Create the reader over [`SERVICE`] alone and grant it the summary, as an
    /// administrator does. Returns that grant as an assignment, which names no
    /// parent, for the readers a journey creates over its own.
    ///
    /// # Panics
    /// Panics when the server refuses the administrator.
    async fn grant(server: &WyrdTestServer, origin: &str, password: &str) -> Value {
        let user = server
            .bootstrap_user("board-verify-access", &["admin"])
            .await
            .expect("the access administrator bootstraps");
        let client = WyrdClient::from_environment(Environment::from([
            ("WYRD_SERVER_URL", origin),
            ("WYRD_ACCESS_TOKEN", user.jwt().expect("a user has a token")),
        ]))
        .expect("the administrator connects");
        let grants = ExecutionGrants::connect_with(&client)
            .await
            .expect("the role is defined");
        let parent = CardPermissionScope::family(
            CardKind::Service,
            CardName::new(SERVICE).expect("a Service name"),
        );
        let reader = grants
            .principals()
            .create_user(&CreateUserRequest {
                username: READER.to_owned(),
                password: SecretBearer::new(password.to_owned()),
                assignments: vec![ScopedRoleAssignment {
                    role: "viewer".to_owned(),
                    scope: PermissionScope::Card(parent),
                }],
            })
            .await
            .expect("the reader is created");
        let subject = BindingSubject::Principal {
            id: reader.principal_id,
            kind: PrincipalKindTag::User,
        };
        let bound = grants
            .bind(&subject, &[], &[ExecutionGrant::Summary])
            .await
            .expect("the summary is granted");
        json!({ "role": bound[0].role, "scope": bound[0].scope })
    }

    /// Where the browser reaches this server.
    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    /// What the journeys need to find the executions.
    pub(crate) const fn fixture(&self) -> &Value {
        &self.fixture
    }

    /// Stop the server.
    ///
    /// # Panics
    /// Panics when shutdown fails.
    pub(crate) async fn shutdown(self) {
        self.server
            .shutdown()
            .await
            .expect("the Verify server shuts down");
    }
}
