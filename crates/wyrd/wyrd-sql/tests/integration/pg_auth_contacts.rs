mod pg_tests {
    //! Durable proof that verified-contact replacement keeps one revision
    //! history: a write takes effect only at the revision its proof was
    //! begun against, including two first contacts racing with no row to
    //! lock.

    use tracing::Instrument as _;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_dev_fixtures::statements::StatementCapture;
    use wyrd_spec::auth::Sha256Hex;
    use wyrd_sql::queries::auth::contacts::billing_contacts;
    use wyrd_sql::queries::auth::{
        consume_password_reset, insert_local_user, insert_password_reset, replace_verified_contact,
        verified_contact_for_update,
    };

    /// Two verifications begun against no contact race: exactly one inserts
    /// revision one, the other changes nothing, and a later write at a stale
    /// revision is refused while the current one advances.
    ///
    /// # Panics
    /// Panics when both racing writes succeed, neither does, or a stale write
    /// takes effect.
    #[tokio::test]
    async fn contact_replacement_takes_effect_only_at_its_expected_revision() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let user = Uuid::now_v7();
        let mut conn = fixture.tenant_conn().await.expect("conn opens");
        insert_local_user(
            &mut conn,
            user,
            "ada",
            "$argon2id$v=19$m=19456,t=2,p=1$x$y",
            None,
        )
        .await
        .expect("user inserts");
        conn.commit().await.expect("user commits");

        let mut first = fixture.tenant_conn().await.expect("conn opens");
        let mut second = fixture.tenant_conn().await.expect("conn opens");
        assert!(
            verified_contact_for_update(&mut first, user)
                .await
                .expect("read runs")
                .is_none()
        );
        assert!(
            verified_contact_for_update(&mut second, user)
                .await
                .expect("read runs")
                .is_none()
        );
        let won = replace_verified_contact(&mut first, user, "a@example.test", 0)
            .await
            .expect("first write runs");
        let (lost, ()) = tokio::join!(
            async {
                let lost = replace_verified_contact(&mut second, user, "b@example.test", 0)
                    .await
                    .expect("second write runs");
                second.commit().await.expect("second commits");
                lost
            },
            async { first.commit().await.expect("first commits") },
        );
        assert_eq!((won, lost), (Some(1), None));

        let mut conn = fixture.tenant_conn().await.expect("conn opens");
        assert_eq!(
            replace_verified_contact(&mut conn, user, "c@example.test", 0)
                .await
                .expect("stale write runs"),
            None
        );
        assert_eq!(
            replace_verified_contact(&mut conn, user, "c@example.test", 1)
                .await
                .expect("current write runs"),
            Some(2)
        );
        let stored = verified_contact_for_update(&mut conn, user)
            .await
            .expect("read runs")
            .expect("a contact");
        assert_eq!(
            (stored.address.as_str(), stored.revision),
            ("c@example.test", 2)
        );
        conn.commit().await.expect("commits");
    }

    /// A mailed reset replaces the User's earlier mailed resets but never an
    /// operator-issued one, keeps the contact revision it was sent to, and
    /// each code is consumed at most once, even by two racing redemptions.
    ///
    /// # Panics
    /// Panics when a replaced code survives, an operator code is replaced,
    /// the revision is lost, or a code is consumed twice.
    #[tokio::test]
    async fn mailed_resets_replace_mailed_codes_and_are_consumed_once() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let user = Uuid::now_v7();
        let code = |n: u8| Sha256Hex::digest(&[n]);
        let mut conn = fixture.tenant_conn().await.expect("conn opens");
        insert_local_user(
            &mut conn,
            user,
            "ada",
            "$argon2id$v=19$m=19456,t=2,p=1$x$y",
            None,
        )
        .await
        .expect("user inserts");
        for (n, contact_revision) in [(1, None), (2, Some(1)), (3, Some(1))] {
            insert_password_reset(
                &mut conn,
                Uuid::now_v7(),
                &code(n),
                user,
                0,
                user,
                contact_revision,
            )
            .await
            .expect("reset inserts");
        }
        conn.commit().await.expect("resets commit");

        let mut conn = fixture.tenant_conn().await.expect("conn opens");
        assert_eq!(
            consume_password_reset(&mut conn, &code(2))
                .await
                .expect("consume runs"),
            None,
            "the newer mailed code replaced it"
        );
        conn.commit().await.expect("commits");

        let mut first = fixture.tenant_conn().await.expect("conn opens");
        let mut second = fixture.tenant_conn().await.expect("conn opens");
        let won = consume_password_reset(&mut first, &code(3))
            .await
            .expect("first consume runs");
        let (lost, ()) = tokio::join!(
            async {
                let lost = consume_password_reset(&mut second, &code(3))
                    .await
                    .expect("second consume runs");
                second.commit().await.expect("second commits");
                lost
            },
            async { first.commit().await.expect("first commits") },
        );
        assert_eq!(won.map(|row| row.contact_revision), Some(Some(1)));
        assert_eq!(lost, None, "a code is consumed once");

        let mut conn = fixture.tenant_conn().await.expect("conn opens");
        let operator = consume_password_reset(&mut conn, &code(1))
            .await
            .expect("consume runs")
            .expect("the operator code survives mailed codes");
        assert_eq!(operator.contact_revision, None);
        conn.commit().await.expect("commits");
    }

    /// The discovery tables hold no address, only keyed digests, force
    /// row-level security, and refuse a tenant login outright with
    /// permission denied while the platform owner writes them.
    ///
    /// # Panics
    /// Panics when a column beyond the minimal projection exists, RLS is not
    /// forced, or a tenant connection is not refused with SQLSTATE 42501.
    #[tokio::test]
    async fn discovery_tables_hold_only_digests_behind_forced_rls() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool opens");
        let columns = |table: &'static str| {
            let superuser = superuser.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT column_name::text FROM information_schema.columns
                      WHERE table_schema = 'platform' AND table_name = $1
                      ORDER BY ordinal_position",
                )
                .bind(table)
                .fetch_all(&superuser)
                .await
                .expect("columns read")
            }
        };
        assert_eq!(
            columns("workspace_directory").await,
            [
                "data_tenant_id",
                "user_id",
                "address_key",
                "contact_revision"
            ]
        );
        assert_eq!(
            columns("discovery_proofs").await,
            [
                "proof_hash",
                "browser_binding_hash",
                "read_until",
                "expires_at"
            ]
        );
        let forced: Vec<(String, bool, bool)> = sqlx::query_as(
            "SELECT relname::text, relrowsecurity, relforcerowsecurity FROM pg_class
              WHERE relnamespace = 'platform'::regnamespace
                AND relname IN ('workspace_directory', 'discovery_proofs')
              ORDER BY relname",
        )
        .fetch_all(&superuser)
        .await
        .expect("security reads");
        assert_eq!(
            forced,
            [
                ("discovery_proofs".to_owned(), true, true),
                ("workspace_directory".to_owned(), true, true),
            ]
        );

        let user = Uuid::now_v7();
        let mut conn = fixture.tenant_conn().await.expect("conn opens");
        insert_local_user(
            &mut conn,
            user,
            "ada",
            "$argon2id$v=19$m=19456,t=2,p=1$x$y",
            None,
        )
        .await
        .expect("user inserts");
        conn.commit().await.expect("user commits");
        sqlx::query(
            "INSERT INTO platform.workspace_directory
                 (data_tenant_id, user_id, address_key, contact_revision)
             VALUES ($1, $2, sha256('key'::bytea), 1)",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(user)
        .execute(&superuser)
        .await
        .expect("an entry inserts");
        sqlx::query(
            "INSERT INTO platform.discovery_proofs
                 (proof_hash, browser_binding_hash, read_until, expires_at)
             VALUES (sha256('p'::bytea), sha256('b'::bytea), now(), now())",
        )
        .execute(&superuser)
        .await
        .expect("a proof inserts");
        for table in ["platform.workspace_directory", "platform.discovery_proofs"] {
            let mut conn = fixture.tenant_conn().await.expect("conn opens");
            let refused = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table}"
            )))
            .fetch_one(&mut **conn.transaction())
            .await
            .expect_err("a tenant login cannot read the table");
            assert_eq!(
                refused
                    .as_database_error()
                    .and_then(sqlx::error::DatabaseError::code)
                    .as_deref(),
                Some("42501"),
                "{table} refuses a tenant login with permission denied: {refused}"
            );
        }
    }

    /// Seeds Users `$2` to `$3` of workspace `$1`, each `active` with a contact
    /// and a viewer's Role for the whole workspace.
    const MEMBERS_SQL: &str = "
        WITH viewer AS (
            INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions)
            VALUES (wyrd.uuid_v7(), $1, 'reader-' || $2,
                    '[{\"resource\": \"card\", \"action\": \"read\"}]')
            RETURNING id),
        member AS (
            INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
            SELECT wyrd.uuid_v7(), $1, 'member-' || g, 'password', 'active'
              FROM generate_series($2::int, $3::int) g
            RETURNING id, email),
        contact AS (
            INSERT INTO wyrd.auth_user_contacts (data_tenant_id, user_id, address)
            SELECT $1, id, email || '@example.test' FROM member)
        INSERT INTO wyrd.auth_role_bindings
               (data_tenant_id, id, role_id, user_id, scope, source)
        SELECT $1, wyrd.uuid_v7(), viewer.id, member.id, '\"all\"', 'direct'
          FROM viewer, member";

    /// Makes the member called `$2` of workspace `$1` a `billing-$2` holding
    /// `policy:write` over scope `$3`, through a Group of its own when `$4`.
    const GRANT_SQL: &str = "
        WITH member AS (
            SELECT id FROM wyrd.auth_users WHERE data_tenant_id = $1 AND email = $2),
        role AS (
            INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions)
            VALUES (wyrd.uuid_v7(), $1, 'billing-' || $2,
                    '[{\"resource\": \"policy\", \"action\": \"write\"}]')
            RETURNING id),
        team AS (
            INSERT INTO wyrd.auth_groups (data_tenant_id, id, name)
            SELECT $1, wyrd.uuid_v7(), 'billing-' || $2 WHERE $4
            RETURNING id),
        joined AS (
            INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
            SELECT $1, team.id, member.id FROM team, member)
        INSERT INTO wyrd.auth_role_bindings
               (data_tenant_id, id, role_id, user_id, group_id, scope, source)
        SELECT $1, wyrd.uuid_v7(), role.id, CASE WHEN NOT $4 THEN member.id END,
               (SELECT id FROM team), $3::jsonb, 'direct'
          FROM role, member";

    /// Only active Users who hold `policy:write` for the whole workspace are
    /// billing contacts, directly or through a Group, each once. Finding them is
    /// one statement at 1 and 50 members.
    ///
    /// # Panics
    /// Panics when seeding fails, a contact is missing, repeated or not an
    /// administrator, or the read grows.
    #[tokio::test]
    async fn billing_contacts_are_administrators_found_in_one_statement() {
        let capture = StatementCapture::installed(&["billing_contacts"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let members = async |first: i32, last: i32| {
            sqlx::query(MEMBERS_SQL)
                .bind(tenant.as_uuid())
                .bind(first)
                .bind(last)
                .execute(&superuser)
                .await
                .expect("members seed");
        };
        let grant = async |member: &str, scope: &str, grouped: bool| {
            sqlx::query(GRANT_SQL)
                .bind(tenant.as_uuid())
                .bind(member)
                .bind(scope)
                .bind(grouped)
                .execute(&superuser)
                .await
                .expect("a grant seeds");
        };
        let found = async || {
            let mut conn = fixture.tenant_conn().await.expect("connects");
            capture.take();
            let contacts = billing_contacts(&mut conn)
                .instrument(tracing::info_span!("billing_contacts"))
                .await
                .expect("contacts read");
            let ran = capture.take();
            assert_eq!(ran.len(), 1, "{ran:?}");
            let mut found: Vec<_> = contacts.into_iter().map(|(_, address)| address).collect();
            found.sort();
            found
        };

        members(1, 1).await;
        assert_eq!(found().await, [""; 0], "a viewer is no contact");
        grant("member-1", "\"all\"", false).await;
        assert_eq!(found().await, ["member-1@example.test"]);

        members(2, 50).await;
        grant("member-2", "\"all\"", true).await;
        grant("member-3", r#"{"space": "one"}"#, false).await;
        grant("member-4", "\"all\"", false).await;
        sqlx::query("UPDATE wyrd.auth_users SET status = 'suspended' WHERE email = 'member-4'")
            .execute(&superuser)
            .await
            .expect("a member is suspended");
        // Holding it twice is one message.
        sqlx::query(
            "INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
             SELECT $1, g.id, u.id FROM wyrd.auth_groups g, wyrd.auth_users u
              WHERE g.data_tenant_id = $1 AND u.data_tenant_id = $1 AND u.email = 'member-1'",
        )
        .bind(tenant.as_uuid())
        .execute(&superuser)
        .await
        .expect("a member joins");
        let administrators = ["member-1@example.test", "member-2@example.test"];
        assert_eq!(found().await, administrators);
    }
}
