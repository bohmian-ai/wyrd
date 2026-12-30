//! Delivery of a scheduled failure whose completed job is gone.
//!
//! Each journey holds the dispatches of a real scheduled failure pending,
//! removes the completed job as a fixture, and restarts the server inside the
//! five-minute delivery deadline.

use wyrd_runtime::builtin_roles::BUILTIN_ROLES;

use super::*;

/// Role [`Delivery::silent_role`] seeds.
pub(super) const SILENT_ROLE: &str = "workload_silent";

impl Delivery {
    /// The execution the due binding was scheduled as, which is none of
    /// `known`.
    ///
    /// # Panics
    /// Panics when nothing is scheduled in time.
    pub(crate) async fn scheduled(&self, known: &[ExecutionId]) -> ExecutionId {
        self.new_run(known).await
    }

    /// Seed a Verifier and an administrator on `server`, whose providers are
    /// `mock`.
    ///
    /// # Panics
    /// Panics when seeding fails.
    pub(crate) async fn on(server: WyrdTestServer, mock: MockServer) -> Self {
        let tenant = server.pg_fixture().data_tenant_id();
        let seed = VerificationFixture::provision(server.state(), tenant)
            .await
            .expect("tenant provisions");
        let verifier = seed
            .drift_verifier("drift")
            .await
            .expect("verifier registers");
        let jwt = match server
            .bootstrap_user("operator-admin", &["admin"])
            .await
            .expect("admin bootstraps")
        {
            Bootstrap::User { jwt, .. } => jwt,
            Bootstrap::Machine { .. } => panic!("admin bootstrap returned a machine"),
        };
        let assertion = server
            .pg_fixture()
            .superuser_pool()
            .expect("fixture exposes a superuser pool");
        Self {
            server,
            seed,
            verifier,
            jwt,
            assertion,
            mock,
            since: Utc::now() - TimeDelta::hours(1),
            publication: None,
        }
    }

    /// Seed [`SILENT_ROLE`]: the built-in `workload` Role without
    /// `destinations:invoke`.
    ///
    /// # Panics
    /// Panics when the Role cannot be seeded.
    pub(super) async fn silent_role(&self) {
        let kept: Vec<_> = BUILTIN_ROLES
            .iter()
            .find(|role| role.name == "workload")
            .expect("the workload Role is built in")
            .operations
            .iter()
            .filter(|held| {
                (&held.resource, &held.action) != (&Resource::Destinations, &Action::Invoke)
            })
            .collect();
        self.server
            .seed_role(SILENT_ROLE, &kept)
            .await
            .expect("the narrowed Role seeds");
    }

    /// Replace the one Role of the runtime account `account` with `role` and
    /// announce the change.
    ///
    /// # Panics
    /// Panics when the account does not hold exactly one Role or the change
    /// cannot be stored.
    pub(super) async fn assign(&self, account: PrincipalId, role: &str) {
        let mut conn = self
            .server
            .tenant_conn_for(self.server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        let assigned = sqlx::query(
            "UPDATE wyrd.auth_role_bindings \
                SET role_id = (SELECT id FROM wyrd.auth_roles WHERE name = $2) \
              WHERE service_account_id = $1",
        )
        .bind(account.as_uuid())
        .bind(role)
        .execute(&mut **conn.transaction())
        .await
        .expect("the Role is replaced");
        assert_eq!(assigned.rows_affected(), 1, "one Role carried it");
        advance_authorization_revision(&mut conn)
            .await
            .expect("the change is announced");
        conn.commit().await.expect("the change commits");
    }

    /// Start a server with the providers connected and accepting everything.
    ///
    /// # Panics
    /// Panics when startup fails.
    async fn start_accepting() -> Self {
        let builder = WyrdTestServer::builder();
        let delivery = Box::pin(Self::boot_from(builder)).await.connected().await;
        Mock::given(method("POST"))
            .and(path("/slack"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
            .mount(&delivery.mock)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&delivery.mock)
            .await;
        delivery
    }

    /// Run the one due occurrence to its failed verdict on a runtime with no
    /// delivery capacity, so its `count` dispatches stay pending, then remove
    /// the completed job; returns the execution and its dispatches.
    ///
    /// # Panics
    /// Panics when a dispatch is attempted, or the job does not complete or
    /// cannot be removed.
    async fn fail_and_remove(
        &self,
        known: &[ExecutionId],
        count: usize,
    ) -> (ExecutionId, BTreeMap<String, DispatchRow>) {
        let limits = RuntimeLimits {
            operator_global_permits: 0,
            ..Self::limits()
        };
        let running = self.spawn(
            self.server.state(),
            &limits,
            &failing_script(1),
            &CapabilityCrash::default(),
        );
        let run = self.new_run(known).await;
        let held = self
            .wait_dispatches(run, count, |row| {
                (row.status.as_str(), row.attempts) == ("pending", 0)
            })
            .await;
        self.acknowledged(run, "completed").await;
        running.stop().await;
        assert_eq!(self.ledger().await, [], "nothing was sent");
        assert_eq!(self.dispatches(run).await, held, "nothing was attempted");
        let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
            .bind(run.as_uuid())
            .execute(&self.assertion)
            .await
            .expect("the completed job is removed");
        assert_eq!(removed.rows_affected(), 1);
        (run, held)
    }

    /// This harness over a restarted server: the same database, storage and
    /// providers in a new process that never saw the removed jobs.
    ///
    /// # Panics
    /// Panics when the server does not restart.
    async fn restarted(self) -> Self {
        let builder =
            WyrdTestServer::builder().with_provider_endpoints_for_test(endpoints(&self.mock));
        let server = Box::pin(self.server.restart_bound(builder))
            .await
            .expect("the server restarts");
        let seed = VerificationFixture::provision(server.state(), server.data_tenant_id())
            .await
            .expect("tenant provisions");
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("operator-admin-restarted", &["admin"])
            .await
            .expect("admin bootstraps")
        else {
            panic!("admin bootstrap returned a machine");
        };
        Self {
            server,
            seed,
            jwt,
            ..self
        }
    }

    /// Require that no job is left in the queue.
    ///
    /// # Panics
    /// Panics when one is.
    async fn require_no_job(&self) {
        assert_eq!(
            self.seed.executions().await.expect("executions read"),
            [],
            "delivery neither needs nor recreates the job"
        );
    }
}

/// A scheduled failure is delivered after its completed job is removed and
/// the server restarts: each pending dispatch keeps its identity, is
/// authorized for its owner, and sends its one request, and the retained
/// history serves the delivery although the job no longer exists. Cancelling
/// the execution then answers how it ended and leaves both dispatches as they
/// were.
///
/// # Panics
/// Panics when a dispatch is stranded, replaced or sent twice, its status is
/// not served, or cancellation changes anything.
#[tokio::test]
async fn a_scheduled_failure_is_delivered_after_its_job_is_removed() {
    let delivery = Delivery::start_accepting().await;
    let posted = delivery.reaction("posted", slack("C0123456789")).await;
    let hooked = delivery
        .reaction("hooked", hook(&delivery.mock.uri(), "/hook"))
        .await;
    delivery.fail_binding("owner", &[&posted, &hooked]).await;
    let (run, held) = delivery.fail_and_remove(&[], 2).await;

    let delivery = delivery.restarted().await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let rows = delivery
        .wait_dispatches(run, 2, |row| row.status == "delivered")
        .await;
    for (digest, row) in &rows {
        assert_eq!(
            (row.dispatch_id, row.attempts),
            (held[digest].dispatch_id, 1)
        );
    }
    let detail = delivery.delivery(rows[&posted.digest].dispatch_id).await;
    assert_eq!(attempts(&detail), [(1, "delivered", None, false)]);
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{run}");
    let (_, before) = delivery.call(Method::GET, &uri, None).await;
    let served = before["dispatches"].as_array().map(Vec::len);
    assert_eq!(served, Some(2), "{before}");
    let cancel = format!("{uri}/cancel");
    let (status, body) = delivery.call(Method::POST, &cancel, None).await;
    assert_eq!(
        (status, &body["status"]),
        (StatusCode::OK, &json!("completed")),
        "{body}"
    );
    assert_eq!(delivery.call(Method::GET, &uri, None).await.1, before);
    assert_eq!(delivery.dispatches(run).await, rows);
    running.stop().await;

    let posts = delivery.requests("/slack").await;
    assert_eq!(posts.len(), 1);
    assert_eq!(
        posts[0].body_json::<Value>().expect("slack JSON")["channel"],
        "C0123456789"
    );
    let hooks = delivery.requests("/hook").await;
    assert_eq!(hooks.len(), 1);
    assert_eq!(
        hooks[0].headers["idempotency-key"],
        rows[&hooked.digest].dispatch_id.to_string()
    );
    assert_eq!(
        hooks[0].body_json::<Value>().expect("hook JSON")["execution"],
        run.to_string()
    );
    assert_eq!(delivery.ledger().await.len(), 2, "nothing else was sent");
    delivery.require_no_job().await;
    delivery.server.shutdown().await.expect("the server stops");
}

/// With its job removed, a dispatch still cannot exceed what its owner may do
/// now or could do when the failure was accepted: one owner loses
/// `destinations:invoke` after the failure, another only gains it afterwards,
/// and after a restart both dispatches are refused without a request.
///
/// # Panics
/// Panics when either owner's dispatch sends a request or settles
/// differently.
#[tokio::test]
async fn a_removed_job_still_bounds_its_dispatch_authority() {
    let delivery = Delivery::start_accepting().await;
    delivery.silent_role().await;
    let revoked = delivery.reaction("revoked", slack("CREVOKED")).await;
    let widened = delivery.reaction("widened", slack("CWIDENED")).await;
    let account = async |name| {
        let account = delivery.seed.runtime_account(name).await;
        account.expect("runtime account reads")
    };
    delivery.fail_binding("revoked", &[&revoked]).await;
    let (lost, _) = delivery.fail_and_remove(&[], 1).await;
    delivery.assign(account("revoked").await, SILENT_ROLE).await;

    // Nothing schedules until the next runtime, so this owner's failure is
    // accepted without the grant.
    delivery.fail_binding("widened", &[&widened]).await;
    let late = account("widened").await;
    delivery.assign(late, SILENT_ROLE).await;
    let (gained, _) = delivery.fail_and_remove(&[lost], 1).await;
    delivery.assign(late, "workload").await;

    let delivery = delivery.restarted().await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    for (run, reaction) in [(lost, &revoked), (gained, &widened)] {
        let rows = delivery
            .wait_dispatches(run, 1, |row| row.status == "failed")
            .await;
        let row = &rows[&reaction.digest];
        assert_eq!(
            (row.attempts, row.error_code.as_deref()),
            (1, Some("authority_refused"))
        );
    }
    running.stop().await;
    assert_eq!(delivery.ledger().await, [], "neither owner sent anything");
    delivery.require_no_job().await;
    delivery.server.shutdown().await.expect("the server stops");
}
