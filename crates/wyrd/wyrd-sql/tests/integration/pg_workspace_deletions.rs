mod pg_tests {
    //! When a workspace deletion can be undone, what keeps its removal waiting,
    //! what removal leaves, and how a restored database learns what it lost.

    use std::time::Duration;

    use serde_json::json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::Permission;
    use wyrd_sql::TenantConn;
    use wyrd_sql::queries::auth::{SubjectColumns, insert_local_user, insert_verified_contact};
    use wyrd_sql::queries::platform::provisioning::set_tenant_suspended;
    use wyrd_sql::queries::platform::tenant_resolver::tenant_admits_credentials;
    use wyrd_sql::queries::workspace_deletions::{
        self as deletions, DeletionDecision, DeletionState, Reapplied, RemovalStart,
        RequestOutcome, WorkspaceDeletionRow,
    };

    /// The recovery every case requests.
    const WINDOW: Duration = Duration::from_hours(720);

    /// Runs `$call` in one committed operator transaction bound to `$conn`.
    macro_rules! decide {
        ($fixture:expr, |$conn:ident| $call:expr) => {{
            let mut $conn = $fixture
                .operator_pool()
                .begin_platform_audited()
                .await
                .expect("operator session");
            let outcome = $call.await.expect("statement runs");
            $conn.commit().await.expect("commits");
            outcome
        }};
    }

    /// Keeps `tenant`'s latest decision and starts its removal, as one pass does.
    ///
    /// # Panics
    /// Panics when it has no deletion or a statement fails.
    async fn begin(fixture: &PgFixture, tenant: DataTenantId) -> RemovalStart {
        let revision = read(fixture, tenant).await.0.revision;
        deletions::journaled(fixture.operator_pool(), tenant, revision)
            .await
            .expect("records");
        decide!(fixture, |c| deletions::start_removal(
            &mut c, tenant, revision
        ))
    }

    /// Whether another session waits for a lock that `conn`'s transaction holds.
    ///
    /// # Panics
    /// Panics when a read fails.
    async fn blocks_another(conn: &mut TenantConn<'_>) -> bool {
        // The activity view is otherwise frozen for a transaction.
        sqlx::query("SELECT pg_stat_clear_snapshot()")
            .execute(&mut **conn.transaction())
            .await
            .expect("snapshot clears");
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
              WHERE datname = current_database()
                AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("activity reads")
    }

    /// Runs one fixture statement over `tenant` as the operator.
    ///
    /// # Panics
    /// Panics when Postgres refuses it.
    async fn run(fixture: &PgFixture, tenant: DataTenantId, sql: &'static str) {
        sqlx::query(sql)
            .bind(tenant.as_uuid())
            .execute(fixture.operator_pool().pool())
            .await
            .expect("fixture statement runs");
    }

    /// Ends `tenant`'s recovery window now.
    ///
    /// # Panics
    /// Panics when Postgres refuses the update.
    async fn end_recovery(fixture: &PgFixture, tenant: DataTenantId) {
        run(
            fixture,
            tenant,
            "UPDATE platform.workspace_deletions
                SET recover_until = statement_timestamp() - interval '1 second'
              WHERE data_tenant_id = $1",
        )
        .await;
    }

    /// `tenant`'s stored deletion and whether it can still be undone.
    ///
    /// # Panics
    /// Panics when it has none.
    async fn read(fixture: &PgFixture, tenant: DataTenantId) -> (WorkspaceDeletionRow, bool) {
        deletions::deletion(fixture.operator_pool(), tenant)
            .await
            .expect("deletion reads")
            .expect("a deletion exists")
    }

    /// `tenant`'s directory status and whether its credentials are admitted.
    ///
    /// # Panics
    /// Panics when a read fails.
    async fn admission(fixture: &PgFixture, tenant: DataTenantId) -> (String, bool) {
        let status =
            sqlx::query_scalar("SELECT status FROM platform.tenants WHERE data_tenant_id = $1")
                .bind(tenant.as_uuid())
                .fetch_one(fixture.operator_pool().pool())
                .await
                .expect("status reads");
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("connects");
        let admitted = tenant_admits_credentials(&mut conn, tenant)
            .await
            .expect("admission reads");
        (status, admitted)
    }

    /// Seeds a workspace called `slug` with an account that has bindings, so
    /// removal meets rows that reference each other.
    ///
    /// # Panics
    /// Panics when seeding fails.
    async fn populated(fixture: &PgFixture, slug: &str) -> DataTenantId {
        let tenant = fixture
            .seed_additional_tenant(slug)
            .await
            .expect("tenant seeds");
        let user = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
             VALUES ($2, $1, 'owner@example.com', 'password', 'active')",
        )
        .bind(tenant.as_uuid())
        .bind(user)
        .execute(fixture.operator_pool().pool())
        .await
        .expect("user seeds");
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("connects");
        wyrd_dev_fixtures::pg::bind_test_permissions(
            &mut conn,
            SubjectColumns {
                user_id: Some(user),
                ..SubjectColumns::default()
            },
            &[Permission::policy_write()],
        )
        .await
        .expect("permissions seed");
        conn.commit().await.expect("commits");
        tenant
    }

    /// The exact name is required; the request stops credentials at its
    /// commit and is recorded once. It can be undone until the deadline and
    /// not after, and undoing it admits credentials again.
    ///
    /// # Panics
    /// Panics when the fixture fails or an outcome differs.
    #[tokio::test]
    async fn a_request_fences_until_it_is_undone_in_time() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = populated(&fixture, "fenced").await;
        let by = Uuid::now_v7();
        let name: String = sqlx::query_scalar(
            "SELECT display_name FROM platform.tenants WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(fixture.operator_pool().pool())
        .await
        .expect("name reads");

        let typo = name.to_uppercase() + "?";
        let refused = decide!(fixture, |c| deletions::request(
            &mut c,
            tenant,
            by,
            &typo,
            Some(WINDOW)
        ));
        assert_eq!(refused, RequestOutcome::NameMismatch);
        assert_eq!(
            admission(&fixture, tenant).await,
            ("active".to_owned(), true)
        );

        let owner = DataTenantId::SYSTEM_OWNER;
        let system = decide!(fixture, |c| deletions::request(
            &mut c,
            owner,
            by,
            "",
            Some(WINDOW)
        ));
        assert_eq!(
            system,
            RequestOutcome::Unavailable,
            "the system owner is protected"
        );

        let accepted = decide!(fixture, |c| deletions::request(
            &mut c,
            tenant,
            by,
            &name,
            Some(WINDOW)
        ));
        assert!(matches!(accepted, RequestOutcome::Requested(_)));
        assert_eq!(
            admission(&fixture, tenant).await,
            ("deleting".to_owned(), false)
        );
        let again = decide!(fixture, |c| deletions::request(
            &mut c,
            tenant,
            by,
            &name,
            Some(WINDOW)
        ));
        assert_eq!(again, RequestOutcome::Unavailable);

        assert!(decide!(fixture, |c| deletions::restore(&mut c, tenant, by)).is_some());
        assert_eq!(
            admission(&fixture, tenant).await,
            ("active".to_owned(), true)
        );
        assert!(decide!(fixture, |c| deletions::restore(&mut c, tenant, by)).is_none());

        decide!(fixture, |c| deletions::request(
            &mut c,
            tenant,
            by,
            &name,
            Some(WINDOW)
        ));
        end_recovery(&fixture, tenant).await;
        assert!(!read(&fixture, tenant).await.1);
        assert!(decide!(fixture, |c| deletions::restore(&mut c, tenant, by)).is_none());
        assert_eq!(
            admission(&fixture, tenant).await,
            ("deleting".to_owned(), false)
        );
    }

    /// Removal waits for the deadline, then for a hold, a paid period and an
    /// unsettled checkout or cycle, each named; it starts once all are gone,
    /// however long the renewal a subscription closed for stays unpaid. A hold
    /// placed after that is refused.
    ///
    /// # Panics
    /// Panics when the fixture fails or an outcome differs.
    #[tokio::test]
    async fn removal_waits_for_holds_and_billing() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = populated(&fixture, "blocked").await;
        let by = Uuid::now_v7();
        let hold = Uuid::now_v7();
        assert!(decide!(fixture, |c| deletions::place_hold(
            &mut c, tenant, hold, by, "dispute"
        )));
        request_named(&fixture, tenant, Some(WINDOW)).await;
        let start = begin(&fixture, tenant).await;
        assert_eq!(start, RemovalStart::NotDue, "recovery is still open");

        end_recovery(&fixture, tenant).await;
        run(
            &fixture,
            tenant,
            "INSERT INTO wyrd.subscription_cycles
                    (data_tenant_id, starts_at, ends_at, anchor_at, segments, due_at)
             SELECT $1, at, at + interval '20 days', at,
                    '[{\"plan\": {\"pricing\": {\"base_fee\": \"15\"}}}]',
                    at + interval '20 days'
               FROM (VALUES (statement_timestamp() - interval '30 days'),
                            (statement_timestamp() - interval '10 days')) AS cycles (at)",
        )
        .await;
        let start = begin(&fixture, tenant).await;
        assert_eq!(
            start,
            RemovalStart::Blocked(vec!["hold".into(), "subscription".into(), "payment".into()])
        );
        assert_eq!(read(&fixture, tenant).await.0.blocked_by.len(), 3);

        assert!(decide!(fixture, |c| deletions::release_hold(
            &mut c, tenant, hold, by
        )));
        run(
            &fixture,
            tenant,
            "UPDATE wyrd.subscription_cycles
                SET due_at = CASE WHEN ends_at < statement_timestamp()
                                  THEN statement_timestamp() END,
                    delinquency = CASE WHEN ends_at < statement_timestamp()
                                       THEN '{\"stage\": \"closed\", \"ended\": null}'::jsonb END,
                    ends_at = LEAST(ends_at, statement_timestamp())
              WHERE data_tenant_id = $1",
        )
        .await;
        let start = begin(&fixture, tenant).await;
        assert!(matches!(start, RemovalStart::Started(_)), "{start:?}");
        assert!(
            !decide!(fixture, |c| deletions::place_hold(
                &mut c,
                tenant,
                Uuid::now_v7(),
                by,
                "late"
            )),
            "a hold cannot stop a removal that began"
        );
        assert!(decide!(fixture, |c| deletions::restore(&mut c, tenant, by)).is_none());
    }

    /// Requests `tenant`'s deletion under its stored name.
    ///
    /// # Panics
    /// Panics when it is not accepted.
    async fn request_named(fixture: &PgFixture, tenant: DataTenantId, recovery: Option<Duration>) {
        let name: String = sqlx::query_scalar(
            "SELECT display_name FROM platform.tenants WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(fixture.operator_pool().pool())
        .await
        .expect("name reads");
        let outcome = decide!(fixture, |c| deletions::request(
            &mut c,
            tenant,
            Uuid::now_v7(),
            &name,
            recovery
        ));
        assert!(
            matches!(outcome, RequestOutcome::Requested(_)),
            "{outcome:?}"
        );
    }

    /// An erasure an operator approved has no undo and waits only for writes
    /// already accepted, also for a suspended workspace. Its removal takes
    /// every row but the kept accounting, leaves another workspace alone, and
    /// finishes only from `removing`. The unpaid renewal it was reviewed for
    /// does not hold it back; a hold or another period still to be settled does,
    /// both before it is accepted and before removal starts. That renewal's
    /// payment, or a new subscription that ended the review, refuses the
    /// approval, and withdraws one already given without lifting the
    /// suspension, which cannot be lifted while the erasure is pending either.
    ///
    /// # Panics
    /// Panics when the fixture fails or a row survives.
    #[tokio::test]
    async fn an_approved_erasure_removes_one_workspace_only() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = populated(&fixture, "erased").await;
        let other = populated(&fixture, "untouched").await;
        run(
            &fixture,
            tenant,
            "UPDATE platform.tenants SET status = 'suspended' WHERE data_tenant_id = $1",
        )
        .await;
        run(
            &fixture,
            tenant,
            "INSERT INTO wyrd.subscription_cycles
                    (data_tenant_id, starts_at, ends_at, anchor_at, segments, due_at,
                     delinquency, invoice)
             SELECT $1, at, at + interval '30 days', at,
                    '[{\"plan\": {\"pricing\": {\"base_fee\": \"15\"}}}]', statement_timestamp(),
                    '{\"stage\": \"review\", \"ended\": null}',
                    '{\"receipt\": {\"paid_at\": \"2026-01-01T00:00:00Z\"}}'
               FROM (SELECT statement_timestamp() - interval '130 days' AS at) cycle",
        )
        .await;
        let hold = Uuid::now_v7();
        assert!(decide!(fixture, |c| deletions::place_hold(
            &mut c, tenant, hold, hold, "dispute"
        )));
        let name: String = sqlx::query_scalar(
            "SELECT display_name FROM platform.tenants WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(fixture.operator_pool().pool())
        .await
        .expect("name reads");
        let refused = decide!(fixture, |c| deletions::request(
            &mut c, tenant, hold, &name, None
        ));
        assert_eq!(
            refused,
            RequestOutcome::Blocked(vec!["hold".into(), "payment".into()])
        );
        assert_eq!(admission(&fixture, tenant).await.0, "suspended");
        assert!(decide!(fixture, |c| deletions::release_hold(
            &mut c, tenant, hold, hold
        )));
        let unpaid = "UPDATE wyrd.subscription_cycles
            SET invoice = '{\"receipt\": {\"paid_at\": null}}' WHERE data_tenant_id = $1";
        run(&fixture, tenant, unpaid).await;
        // The period after the reviewed one ended too, with a correction open.
        run(
            &fixture,
            tenant,
            "INSERT INTO wyrd.subscription_cycles
                    (data_tenant_id, starts_at, ends_at, anchor_at, segments, due_at)
             SELECT data_tenant_id, ends_at, ends_at + interval '30 days', anchor_at, segments,
                    statement_timestamp()
               FROM wyrd.subscription_cycles WHERE data_tenant_id = $1",
        )
        .await;
        let refused = decide!(fixture, |c| deletions::request(
            &mut c, tenant, hold, &name, None
        ));
        assert_eq!(refused, RequestOutcome::Blocked(vec!["payment".into()]));
        let settled = "UPDATE wyrd.subscription_cycles SET due_at = NULL
            WHERE data_tenant_id = $1 AND delinquency IS NULL";
        run(&fixture, tenant, settled).await;
        request_named(&fixture, tenant, None).await;
        assert!(!read(&fixture, tenant).await.1, "nothing to undo");
        assert!(
            decide!(fixture, |c| deletions::restore(
                &mut c,
                tenant,
                Uuid::now_v7()
            ))
            .is_none()
        );
        let start = begin(&fixture, tenant).await;
        assert_eq!(start, RemovalStart::NotDue, "accepted writes land first");
        assert!(!decide!(fixture, |c| deletions::finish_removal(
            &mut c, tenant, None
        )));
        let accepted = "UPDATE platform.workspace_deletions
            SET requested_at = requested_at - interval '1 hour' WHERE data_tenant_id = $1";
        run(&fixture, tenant, accepted).await;
        assert!(
            !decide!(fixture, |c| set_tenant_suspended(&mut c, tenant, false)),
            "a workspace approved for erasure is not resumed"
        );
        let another = "UPDATE wyrd.subscription_cycles SET due_at = statement_timestamp()
            WHERE data_tenant_id = $1 AND delinquency IS NULL";
        run(&fixture, tenant, another).await;
        let start = begin(&fixture, tenant).await;
        assert_eq!(start, RemovalStart::Blocked(vec!["payment".into()]));
        run(&fixture, tenant, settled).await;
        for (reason, cleared) in [
            (
                "UPDATE wyrd.subscription_cycles
                    SET invoice = '{\"receipt\": {\"paid_at\": \"2026-01-01T00:00:00Z\"}}'
                  WHERE data_tenant_id = $1",
                unpaid,
            ),
            (
                "UPDATE wyrd.subscription_cycles SET due_at = NULL,
                        delinquency = jsonb_set(delinquency, '{ended}', '{}')
                  WHERE data_tenant_id = $1 AND delinquency IS NOT NULL",
                "UPDATE wyrd.subscription_cycles SET due_at = statement_timestamp(),
                        delinquency = jsonb_set(delinquency, '{ended}', 'null')
                  WHERE data_tenant_id = $1 AND delinquency IS NOT NULL",
            ),
        ] {
            run(&fixture, tenant, reason).await;
            let start = begin(&fixture, tenant).await;
            let RemovalStart::Withdrawn(row) = start else {
                panic!("the workspace paid: {start:?}");
            };
            assert_eq!(row.state, DeletionState::Restored);
            assert_eq!(admission(&fixture, tenant).await.0, "suspended");
            run(&fixture, tenant, cleared).await;
            request_named(&fixture, tenant, None).await;
            run(&fixture, tenant, accepted).await;
        }
        let start = begin(&fixture, tenant).await;
        assert!(matches!(start, RemovalStart::Started(_)), "{start:?}");
        assert_eq!(admission(&fixture, tenant).await.0, "deleting");

        let operator = fixture.operator_pool();
        assert!(
            deletions::remove_rows(operator, tenant)
                .await
                .expect("removes")
                > 0
        );
        assert_eq!(
            deletions::remove_rows(operator, tenant)
                .await
                .expect("removes"),
            0
        );
        let users: Vec<Uuid> = sqlx::query_scalar("SELECT data_tenant_id FROM wyrd.auth_users")
            .fetch_all(&fixture.superuser_pool().expect("superuser"))
            .await
            .expect("users read");
        assert_eq!(
            users,
            [other.as_uuid()],
            "only the other workspace keeps its account"
        );

        assert!(decide!(fixture, |c| deletions::finish_removal(
            &mut c,
            tenant,
            Some(Duration::from_hours(240))
        )));
        let (row, _) = read(&fixture, tenant).await;
        assert_eq!(row.state, DeletionState::Removed);
        assert_eq!(
            row.copies_expire_at
                .zip(row.removed_at)
                .map(|(end, at)| (end - at).num_days()),
            Some(10)
        );
        assert_eq!(
            admission(&fixture, tenant).await,
            ("deleted".to_owned(), false)
        );
        assert_eq!(
            admission(&fixture, other).await,
            ("active".to_owned(), true)
        );
    }

    /// A database that never saw a decision takes it with its original
    /// deadline and holds, and takes it once. A finished removal starts over
    /// with the workspace closed. An older decision changes nothing.
    ///
    /// # Panics
    /// Panics when the fixture fails or an outcome differs.
    #[tokio::test]
    async fn a_lost_decision_is_put_back_as_it_was_made() {
        let source = PgFixture::start().await.expect("fixture starts");
        let tenant = populated(&source, "restored").await;
        let hold = Uuid::now_v7();
        request_named(&source, tenant, Some(WINDOW)).await;
        assert!(decide!(source, |c| deletions::place_hold(
            &mut c,
            tenant,
            hold,
            Uuid::now_v7(),
            "dispute"
        )));
        // The journal holds JSON, so the decision crosses it here too.
        let kept = async || -> DeletionDecision {
            let decision = decide!(source, |c| deletions::decision(&mut c, tenant));
            serde_json::from_value(json!(decision.expect("a decision"))).expect("round-trips")
        };
        let pending = kept().await;

        let older = PgFixture::start().await.expect("fixture starts");
        older
            .seed_additional_tenant_with_uuid(tenant, "restored")
            .await
            .expect("tenant seeds");
        assert_eq!(
            decide!(older, |c| deletions::reapply(&mut c, &pending)),
            Reapplied::Request
        );
        assert_eq!(
            decide!(older, |c| deletions::reapply(&mut c, &pending)),
            Reapplied::Nothing
        );
        let (row, recoverable) = read(&older, tenant).await;
        assert!(recoverable);
        assert_eq!(row.recover_until, pending.deletion.recover_until);
        assert_eq!(
            admission(&older, tenant).await,
            ("deleting".to_owned(), false)
        );
        let held = deletions::holds(older.operator_pool(), tenant).await;
        assert_eq!(held.expect("holds read"), pending.holds);

        // The hold is in this database, and its release only in the journal.
        assert!(decide!(source, |c| deletions::release_hold(
            &mut c,
            tenant,
            hold,
            Uuid::now_v7()
        )));
        let released = kept().await;
        assert!(released.holds[0].released_by.is_some());
        let mut told = pending.clone();
        told.deletion.notified_at = Some(told.deletion.requested_at);
        assert!(told.same_as(&pending), "telling somebody decides nothing");
        let mut unheld = pending.clone();
        unheld.holds.clear();
        assert!(
            !unheld.same_as(&pending),
            "a missing hold is another decision"
        );
        let mut later = pending.clone();
        later.deletion.recover_until = Some(later.deletion.requested_at);
        assert!(!later.same_as(&pending), "so is another deadline");
        assert_eq!(
            decide!(older, |c| deletions::reapply(&mut c, &released)),
            Reapplied::Decision
        );
        let known = decide!(older, |c| deletions::decision(&mut c, tenant));
        assert_eq!(known.expect("a decision").holds, released.holds);
        end_recovery(&older, tenant).await;
        assert!(
            matches!(begin(&older, tenant).await, RemovalStart::Started(_)),
            "nothing holds it any longer"
        );

        let mut removed = released.clone();
        removed.deletion.revision += 2;
        removed.deletion.state = DeletionState::Removed;
        removed.deletion.removing_at = Some(removed.deletion.requested_at);
        removed.deletion.removed_at = Some(removed.deletion.requested_at);
        assert_eq!(
            decide!(older, |c| deletions::reapply(&mut c, &removed)),
            Reapplied::Decision
        );
        assert_eq!(read(&older, tenant).await.0.state, DeletionState::Removing);
        assert_eq!(
            admission(&older, tenant).await,
            ("deleted".to_owned(), false)
        );
        assert_eq!(
            decide!(older, |c| deletions::reapply(&mut c, &pending)),
            Reapplied::Nothing
        );

        let empty = PgFixture::start().await.expect("fixture starts");
        assert_eq!(
            decide!(empty, |c| deletions::reapply(&mut c, &removed)),
            Reapplied::Nothing,
            "a database from before the workspace has nothing to fence"
        );
    }

    /// A hold placed while an approved erasure starts never deadlocks with it,
    /// whether the erasure would remove a suspended workspace or be withdrawn
    /// from one that paid. The hold wins, and the start that waited for it does
    /// nothing on the decision it was claimed for, even once the new one is kept.
    /// Nor does a start on the new decision before it is kept.
    /// The next start sees both the hold and the payment.
    ///
    /// # Panics
    /// Panics when either transaction fails or the erasure acts on the old
    /// decision.
    #[tokio::test]
    async fn a_hold_and_a_starting_erasure_take_turns() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let operator = fixture.operator_pool();
        for (slug, status, paid) in [("removed", "suspended", false), ("paid", "active", true)] {
            let tenant = populated(&fixture, slug).await;
            sqlx::query("UPDATE platform.tenants SET status = $2 WHERE data_tenant_id = $1")
                .bind(tenant.as_uuid())
                .bind(status)
                .execute(operator.pool())
                .await
                .expect("status set");
            run(
                &fixture,
                tenant,
                "INSERT INTO wyrd.subscription_cycles
                        (data_tenant_id, starts_at, ends_at, anchor_at, segments, delinquency)
                 SELECT $1, at, at + interval '30 days', at,
                        '[{\"plan\": {\"pricing\": {\"base_fee\": \"15\"}}}]',
                        '{\"stage\": \"review\", \"ended\": null}'
                   FROM (SELECT statement_timestamp() - interval '130 days' AS at) cycle",
            )
            .await;
            request_named(&fixture, tenant, None).await;
            run(
                &fixture,
                tenant,
                "UPDATE platform.workspace_deletions
                    SET requested_at = requested_at - interval '1 hour'
                  WHERE data_tenant_id = $1",
            )
            .await;
            if paid {
                run(
                    &fixture,
                    tenant,
                    "UPDATE wyrd.subscription_cycles
                        SET delinquency = jsonb_set(delinquency, '{ended}', '{}')
                      WHERE data_tenant_id = $1",
                )
                .await;
            }
            let claimed = read(&fixture, tenant).await.0.revision;
            deletions::journaled(operator, tenant, claimed)
                .await
                .expect("records");

            // The hold has taken its first lock, and not yet the deletion's.
            let mut holding = operator.begin_platform_audited().await.expect("operator");
            sqlx::query(
                "SELECT 1 FROM platform.tenants WHERE data_tenant_id = $1 FOR NO KEY UPDATE",
            )
            .bind(tenant.as_uuid())
            .execute(&mut **holding.transaction())
            .await
            .expect("locks");
            let hold = Uuid::now_v7();
            let starting = async {
                decide!(fixture, |c| deletions::start_removal(
                    &mut c, tenant, claimed
                ))
            };
            let (start, ()) = tokio::join!(starting, async {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while !blocks_another(&mut holding).await {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the start never waits"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let placed = deletions::place_hold(&mut holding, tenant, hold, hold, "dispute");
                assert!(placed.await.expect("places"));
                holding.commit().await.expect("commits");
            });
            assert_eq!(start, RemovalStart::NotDue, "{slug}");

            let revision = read(&fixture, tenant).await.0.revision;
            let unkept = decide!(fixture, |c| deletions::start_removal(
                &mut c, tenant, revision
            ));
            assert_eq!(unkept, RemovalStart::NotDue, "{slug}");
            deletions::journaled(operator, tenant, revision)
                .await
                .expect("records");
            let stale = decide!(fixture, |c| deletions::start_removal(
                &mut c, tenant, claimed
            ));
            assert_eq!(stale, RemovalStart::NotDue, "{slug}");
            let next = begin(&fixture, tenant).await;
            if paid {
                assert!(matches!(next, RemovalStart::Withdrawn(_)), "{next:?}");
            } else {
                assert_eq!(next, RemovalStart::Blocked(vec!["hold".into()]));
            }
        }
    }

    /// A hold being released while the workspace's first deletion is requested
    /// ends up released in the journal, which keeps the first entry written
    /// for a revision: a database restored from while the hold was in force
    /// learns the release, and removal starts.
    ///
    /// # Panics
    /// Panics when the fixture fails or the replayed hold is still in force.
    #[tokio::test]
    async fn a_release_racing_the_first_request_survives_a_restore() {
        let source = PgFixture::start().await.expect("fixture starts");
        let older = PgFixture::start().await.expect("fixture starts");
        let tenant = populated(&source, "raced").await;
        older
            .seed_additional_tenant_with_uuid(tenant, "raced")
            .await
            .expect("tenant seeds");
        let hold = Uuid::now_v7();
        for fixture in [&source, &older] {
            assert!(decide!(fixture, |c| deletions::place_hold(
                &mut c, tenant, hold, hold, "dispute"
            )));
        }
        let kept = async || -> DeletionDecision {
            decide!(source, |c| deletions::decision(&mut c, tenant)).expect("a decision")
        };

        let mut release = source
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator session");
        assert!(
            deletions::release_hold(&mut release, tenant, hold, hold)
                .await
                .expect("releases")
        );
        let requested = std::cell::Cell::new(false);
        let (first, ()) = tokio::join!(
            async {
                request_named(&source, tenant, Some(WINDOW)).await;
                let first = kept().await;
                requested.set(true);
                first
            },
            async {
                // The release commits once the request waits for it, or went by.
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while !requested.get() {
                    if blocks_another(&mut release).await {
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline, "the request hangs");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                release.commit().await.expect("commits");
            }
        );

        let last = kept().await;
        let journaled = if last.deletion.revision > first.deletion.revision {
            last
        } else {
            first
        };
        assert_eq!(
            decide!(older, |c| deletions::reapply(&mut c, &journaled)),
            Reapplied::Request
        );
        let held = deletions::holds(older.operator_pool(), tenant).await;
        assert_eq!(held.expect("holds read"), [], "the release was lost");
        end_recovery(&older, tenant).await;
        assert!(matches!(
            begin(&older, tenant).await,
            RemovalStart::Started(_)
        ));
    }

    /// A hold placed or released after an undo is a new decision, so it is
    /// journaled too and never disagrees with the undo's own entry.
    ///
    /// # Panics
    /// Panics when the fixture fails or a change keeps the revision.
    #[tokio::test]
    async fn a_hold_changed_after_an_undo_is_a_new_decision() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = populated(&fixture, "undone").await;
        let (by, hold) = (Uuid::now_v7(), Uuid::now_v7());
        request_named(&fixture, tenant, Some(WINDOW)).await;
        let undone = decide!(fixture, |c| deletions::restore(&mut c, tenant, by));
        let undone = undone.expect("undone").revision;

        assert!(decide!(fixture, |c| deletions::place_hold(
            &mut c, tenant, hold, by, "dispute"
        )));
        assert_eq!(read(&fixture, tenant).await.0.revision, undone + 1);
        assert!(decide!(fixture, |c| deletions::release_hold(
            &mut c, tenant, hold, by
        )));
        let (row, _) = read(&fixture, tenant).await;
        assert_eq!(
            (row.revision, row.state),
            (undone + 2, DeletionState::Restored)
        );
    }

    /// Everyone who could undo the deletion is to be told: whoever's roles
    /// together let them write the policy and manage members, under any name,
    /// directly or through a group. One without a verified address is still named.
    /// Holding only half of that, or access that was revoked, is not enough.
    ///
    /// # Panics
    /// Panics when the fixture fails or another set of people is named.
    #[tokio::test]
    async fn every_administrator_is_told_whatever_their_role_is_called() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let mut conn = fixture.tenant_conn().await.expect("connects");
        let both = [Permission::policy_write(), Permission::users_manage()];
        let [direct, grouped, silent, half, revoked] = [(); 5].map(|()| Uuid::now_v7());
        let group = Uuid::now_v7();
        for (user, name) in [
            (direct, "direct"),
            (grouped, "grouped"),
            (silent, "silent"),
            (half, "half"),
            (revoked, "revoked"),
        ] {
            insert_local_user(&mut conn, user, name, "$argon2id$x", None)
                .await
                .expect("user inserts");
            if user != silent {
                insert_verified_contact(&mut conn, user, &format!("{name}@example.test"))
                    .await
                    .expect("contact inserts");
            }
        }
        sqlx::query(
            "INSERT INTO wyrd.auth_groups (id, data_tenant_id, name) VALUES ($1, $2, 'owners')",
        )
        .bind(group)
        .bind(tenant.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("group inserts");
        sqlx::query(
            "INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
             VALUES ($1, $2, $3)",
        )
        .bind(tenant.as_uuid())
        .bind(group)
        .bind(grouped)
        .execute(&mut **conn.transaction())
        .await
        .expect("membership inserts");
        for user in [direct, silent, half, revoked] {
            let held = if user == half { &both[..1] } else { &both[..] };
            let subject = SubjectColumns {
                user_id: Some(user),
                ..SubjectColumns::default()
            };
            wyrd_dev_fixtures::pg::bind_test_permissions(&mut conn, subject, held)
                .await
                .expect("permissions seed");
        }
        let subject = SubjectColumns {
            group_id: Some(group),
            ..SubjectColumns::default()
        };
        wyrd_dev_fixtures::pg::bind_test_permissions(&mut conn, subject, &both)
            .await
            .expect("permissions seed");
        sqlx::query("UPDATE wyrd.auth_users SET status = 'suspended' WHERE id = $1")
            .bind(revoked)
            .execute(&mut **conn.transaction())
            .await
            .expect("access is revoked");
        conn.commit().await.expect("commits");

        request_named(&fixture, tenant, Some(WINDOW)).await;
        let named = deletions::administrators_to_notify(fixture.operator_pool(), tenant)
            .await
            .expect("reads");
        assert_eq!(
            named,
            [
                (direct, Some("direct@example.test".to_owned())),
                (grouped, Some("grouped@example.test".to_owned())),
                (silent, None),
            ]
        );
    }

    /// One pass holds a deletion until its lease ends, and a finished one is
    /// claimed only while its last decision is not kept elsewhere.
    ///
    /// # Panics
    /// Panics when the fixture fails or a claim differs.
    #[tokio::test]
    async fn a_claim_is_exclusive_until_its_lease_ends() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = populated(&fixture, "claimed").await;
        request_named(&fixture, tenant, Some(WINDOW)).await;
        let operator = fixture.operator_pool();
        let lease = Duration::from_mins(5);
        let claimed = deletions::claim(operator, lease).await.expect("claims");
        let claimed = claimed.expect("a new request is due");
        assert_eq!(
            deletions::claim(operator, lease).await.expect("claims"),
            None
        );

        decide!(fixture, |c| deletions::restore(
            &mut c,
            tenant,
            Uuid::now_v7()
        ));
        let undone = deletions::claim(operator, lease).await.expect("claims");
        let undone = undone.expect("the undo must be kept too");
        assert_eq!(undone.revision, claimed.revision + 1);
        deletions::journaled(operator, tenant, undone.revision)
            .await
            .expect("records");
        run(
            &fixture,
            tenant,
            "UPDATE platform.workspace_deletions SET next_attempt_at = statement_timestamp()
              WHERE data_tenant_id = $1",
        )
        .await;
        assert_eq!(
            deletions::claim(operator, lease).await.expect("claims"),
            None
        );
    }
}
