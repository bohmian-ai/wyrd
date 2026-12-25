//! Tenant-scoped directory of principals a tenant administrator can assign
//! Roles to.
//!
//! Assignable principals are users and Service accounts that are not
//! deleted (see `assignable_principals_union!`).
// raw-query grep allowlist: auth tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use sqlx::types::Uuid;
use wyrd_spec::auth::WorkloadFamily;

use crate::TenantConn;
use crate::queries::auth::roles::role_holders;
use crate::queries::auth::service_accounts::workload_family;

/// Users and Service accounts a tenant administrator can assign Roles to, in
/// one shape. The tenant administrator and the internal `system` writer are
/// absent: their authority is fixed and never re-assigned.
macro_rules! assignable_principals_union {
    () => {
        r"
                SELECT u.id, 'user'::text AS kind, u.status, u.email,
                       u.username AS name, u.display_name,
                       NULL::text AS restriction_kind, NULL::text AS restriction_name
                  FROM wyrd.auth_users u
                 WHERE u.data_tenant_id = wyrd.current_tenant()
                   AND u.status <> 'deleted'
                UNION ALL
                SELECT s.id, s.principal_kind AS kind, s.status, NULL::text AS email,
                       s.name, NULL::text AS display_name,
                       s.restriction_kind, s.restriction_name
                  FROM wyrd.auth_service_accounts s
                 WHERE s.data_tenant_id = wyrd.current_tenant()
                   AND s.principal_kind = 'service'
                   AND s.status <> 'deleted'
        "
    };
}

/// Each assignable principal's scalar columns; each statement below appends
/// its own predicate.
macro_rules! assignable_principals_sql {
    () => {
        concat!(
            r"
        SELECT id, kind, status, email, name, display_name,
               restriction_kind, restriction_name
          FROM (",
            assignable_principals_union!(),
            r") principals
        "
        )
    };
}

/// The distinct `(role, scope)` pairs each listed account holds directly or
/// through a Group, ordered by account, role and scope. Direct bindings and
/// Group memberships are each matched on their own account columns, so both
/// arms read through the account indexes rather than every binding.
const PRINCIPAL_ASSIGNMENTS_SQL: &str = r"
        SELECT principal_id, role, scope
          FROM (
                SELECT coalesce(b.user_id, b.service_account_id) AS principal_id,
                       r.name AS role, b.scope
                  FROM wyrd.auth_role_bindings b
                  JOIN wyrd.auth_roles r
                    ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
                 WHERE b.user_id = ANY($1::uuid[]) OR b.service_account_id = ANY($1::uuid[])
                UNION
                SELECT coalesce(m.user_id, m.service_account_id), r.name, b.scope
                  FROM wyrd.auth_group_memberships m
                  JOIN wyrd.auth_role_bindings b
                    ON b.data_tenant_id = m.data_tenant_id AND b.group_id = m.group_id
                  JOIN wyrd.auth_roles r
                    ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
                 WHERE m.user_id = ANY($1::uuid[]) OR m.service_account_id = ANY($1::uuid[])
               ) assignments
         ORDER BY principal_id, role, scope";

/// The first linked identity issuer of each listed User, by
/// `(created_at, issuer)`.
const FIRST_ISSUERS_SQL: &str = r"
        SELECT DISTINCT ON (user_id) user_id, issuer
          FROM wyrd.auth_user_identities
         WHERE user_id = ANY($1::uuid[])
         ORDER BY user_id, created_at, issuer";

/// The directory filters shared by a page and its status counts: kind, exact
/// email, exact name and Role held at any scope.
macro_rules! principal_filter_sql {
    () => {
        concat!(
            r"
         WHERE ($1::text IS NULL OR kind = $1)
           AND ($2::text IS NULL OR email = $2)
           AND ($3::text IS NULL OR name = $3)
           AND ($4::text IS NULL OR id IN (",
            role_holders!("r.name = $4"),
            r"))"
        )
    };
}

/// One assignable principal by id.
const ASSIGNABLE_PRINCIPAL_BY_ID_SQL: &str =
    concat!(assignable_principals_sql!(), " WHERE id = $1");

/// A filtered keyset page of assignable principals, ordered by id.
const LIST_ASSIGNABLE_PRINCIPALS_SQL: &str = concat!(
    assignable_principals_sql!(),
    principal_filter_sql!(),
    r"
           AND ($5::uuid IS NULL OR id > $5)
         ORDER BY id
         LIMIT $6"
);

/// Status counts over every principal the filters match, ignoring paging.
const COUNT_ASSIGNABLE_PRINCIPALS_SQL: &str = concat!(
    r"
        SELECT count(*) FILTER (WHERE status = 'active') AS active,
               count(*) FILTER (WHERE status = 'suspended') AS suspended
          FROM (",
    assignable_principals_union!(),
    r") principals",
    principal_filter_sql!()
);

/// Every assignable User and Service account, counted by kind and status.
const ACCESS_COUNTS_SQL: &str = r"
        SELECT count(*) FILTER (WHERE kind = 'user' AND status = 'active') AS users_active,
               count(*) FILTER (WHERE kind = 'user' AND status = 'suspended') AS users_suspended,
               count(*) FILTER (WHERE kind = 'service' AND status = 'active') AS services_active,
               count(*) FILTER (WHERE kind = 'service' AND status = 'suspended')
                   AS services_suspended
          FROM (
                SELECT 'user'::text AS kind, status
                  FROM wyrd.auth_users
                 WHERE status <> 'deleted'
                UNION ALL
                SELECT 'service'::text AS kind, status
                  FROM wyrd.auth_service_accounts
                 WHERE principal_kind = 'service'
                   AND status <> 'deleted'
               ) principals";

/// The ids, kinds and label columns of assignable principals in the bound
/// workspace, restricted in each table by `$rows` over the account `a`; no
/// Roles, identities or counts.
macro_rules! principal_choices_union {
    ($rows:literal) => {
        concat!(
            r"
                (SELECT a.id, 'user'::text AS kind, a.display_name, a.username AS name, a.email
                   FROM wyrd.auth_users a
                  WHERE a.data_tenant_id = wyrd.current_tenant()
                    AND a.status <> 'deleted'
                    AND ",
            $rows,
            r")
                UNION ALL
                (SELECT a.id, 'service'::text, NULL::text, a.name, NULL::text
                   FROM wyrd.auth_service_accounts a
                  WHERE a.data_tenant_id = wyrd.current_tenant()
                    AND a.principal_kind = 'service'
                    AND a.status <> 'deleted'
                    AND ",
            $rows,
            ")"
        )
    };
}

/// A keyset page of principal choices. Each table takes its own page in index
/// order, so a page never reads every account.
const PRINCIPAL_CHOICES_SQL: &str = concat!(
    r"
        SELECT id, kind, COALESCE(display_name, name, email, id::text) AS label
          FROM (",
    principal_choices_union!(
        r"($1::uuid IS NULL OR a.id > $1)
                  ORDER BY a.data_tenant_id, a.id
                  LIMIT $2"
    ),
    r"
               ) principals
         ORDER BY id
         LIMIT $2"
);

/// The principal choices among the listed ids, in the order listed. Each id is
/// looked up in turn, so the order needs no sort.
const NAMED_PRINCIPAL_CHOICES_SQL: &str = concat!(
    r"
        SELECT id, kind, COALESCE(display_name, name, email, id::text) AS label
          FROM unnest($1::uuid[]) WITH ORDINALITY AS named (named_id, position)
         CROSS JOIN LATERAL (",
    principal_choices_union!("a.id = named.named_id"),
    r"
               ) principals
         ORDER BY position
         LIMIT $2"
);

/// One assignable principal's scalar columns, without its Roles or sign-in
/// issuer, which [`principal_assignments`] and [`first_identity_issuers`]
/// read for displayed ids only.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AssignablePrincipalRow {
    /// Principal id.
    pub id: Uuid,
    /// Principal kind label: `user` or `service`.
    pub kind: String,
    /// Status label: `active` or `suspended`.
    pub status: String,
    /// Email, for users that have one.
    pub email: Option<String>,
    /// A Service account's name, or a local User's username.
    pub name: Option<String>,
    /// A User's provider-sourced display name.
    pub display_name: Option<String>,
    /// Restricting family kind, for a family-restricted Service account.
    pub restriction_kind: Option<String>,
    /// Restricting family name, for a family-restricted Service account.
    pub restriction_name: Option<String>,
}

/// One distinct `(role, scope)` pair an account holds.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct PrincipalAssignmentRow {
    /// Holding account.
    pub principal_id: Uuid,
    /// Role name.
    pub role: String,
    /// Stored typed scope.
    pub scope: serde_json::Value,
}

/// How many principals matching a directory filter are in each status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct PrincipalStatusCountsRow {
    /// Active principals.
    pub active: i64,
    /// Suspended principals.
    pub suspended: i64,
}

/// How many assignable Users and Service accounts are in each status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct AccessCountsRow {
    /// Active Users.
    pub users_active: i64,
    /// Suspended Users.
    pub users_suspended: i64,
    /// Active Service accounts.
    pub services_active: i64,
    /// Suspended Service accounts.
    pub services_suspended: i64,
}

impl AssignablePrincipalRow {
    /// The account's restricting family, when it has one.
    ///
    /// # Errors
    /// Returns [`sqlx::Error::Decode`] when the stored pair is malformed.
    pub fn workload_family(&self) -> Result<Option<WorkloadFamily>, sqlx::Error> {
        workload_family(
            self.restriction_kind.as_deref(),
            self.restriction_name.as_deref(),
        )
    }
}

/// Exact-match filters and keyset position for
/// [`list_assignable_principals`]. `None` leaves a dimension unfiltered.
#[derive(Debug, Clone, Copy, Default)]
pub struct PrincipalFilter<'a> {
    /// Kind label: `user` or `service`.
    pub kind: Option<&'a str>,
    /// Exact email; only users carry one.
    pub email: Option<&'a str>,
    /// Exact name: a Service account's name or a local User's username.
    pub name: Option<&'a str>,
    /// Role name the principal holds at any scope, directly or through a
    /// Group.
    pub role: Option<&'a str>,
    /// Return only principals whose id sorts after this one.
    pub after: Option<Uuid>,
}

/// Resolve one assignable principal by id.
///
/// Returns `None` for an id that is unknown, deleted, in another tenant, or
/// names the tenant administrator or `system` writer, so a caller can refuse
/// all of them identically without enumerating which.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn assignable_principal(
    conn: &mut TenantConn<'_>,
    id: Uuid,
) -> Result<Option<AssignablePrincipalRow>, sqlx::Error> {
    sqlx::query_as::<_, AssignablePrincipalRow>(ASSIGNABLE_PRINCIPAL_BY_ID_SQL)
        .bind(id)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// List up to `limit` assignable principals matching `filter`, ordered by id.
///
/// Paging is keyset on the id: pass the last id of a page as
/// `filter.after` to read the next page. Ids are UUIDv7, so the order is
/// creation order.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn list_assignable_principals(
    conn: &mut TenantConn<'_>,
    filter: PrincipalFilter<'_>,
    limit: i64,
) -> Result<Vec<AssignablePrincipalRow>, sqlx::Error> {
    sqlx::query_as::<_, AssignablePrincipalRow>(LIST_ASSIGNABLE_PRINCIPALS_SQL)
        .bind(filter.kind)
        .bind(filter.email)
        .bind(filter.name)
        .bind(filter.role)
        .bind(filter.after)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// One assignable principal's id, kind and the label a choice list shows.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PrincipalChoiceRow {
    /// Principal id.
    pub id: Uuid,
    /// Principal kind label: `user` or `service`.
    pub kind: String,
    /// Display name, else account name, else email, else the id.
    pub label: String,
}

/// List up to `limit` assignable principals' ids, kinds and labels, ordered by id,
/// in one statement.
///
/// With `ids`, only those principals are returned, so a caller resolves
/// every principal it already references in one batch. Either way the page
/// starts after `after`, when given. Deleted principals, the tenant
/// administrator and the `system` writer are never returned.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn list_principal_choices(
    conn: &mut TenantConn<'_>,
    ids: Option<&[Uuid]>,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<PrincipalChoiceRow>, sqlx::Error> {
    let query = if let Some(ids) = ids {
        let mut ids = ids.to_vec();
        ids.retain(|id| after.is_none_or(|after| *id > after));
        ids.sort_unstable();
        ids.dedup();
        sqlx::query_as(NAMED_PRINCIPAL_CHOICES_SQL).bind(ids)
    } else {
        sqlx::query_as(PRINCIPAL_CHOICES_SQL).bind(after)
    };
    query.bind(limit).fetch_all(&mut **conn.transaction()).await
}

/// The distinct `(role, scope)` pairs each of `ids` holds, directly or
/// through a Group, in one statement.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn principal_assignments(
    conn: &mut TenantConn<'_>,
    ids: &[Uuid],
) -> Result<Vec<PrincipalAssignmentRow>, sqlx::Error> {
    sqlx::query_as::<_, PrincipalAssignmentRow>(PRINCIPAL_ASSIGNMENTS_SQL)
        .bind(ids)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// The first linked identity issuer of each of `user_ids` that has one, as
/// `(user id, issuer)`, in one statement.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn first_identity_issuers(
    conn: &mut TenantConn<'_>,
    user_ids: &[Uuid],
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as::<_, (Uuid, String)>(FIRST_ISSUERS_SQL)
        .bind(user_ids)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Count the principals in each status that `filter` matches, across every
/// page; `filter.after` is ignored.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn count_assignable_principals(
    conn: &mut TenantConn<'_>,
    filter: PrincipalFilter<'_>,
) -> Result<PrincipalStatusCountsRow, sqlx::Error> {
    sqlx::query_as::<_, PrincipalStatusCountsRow>(COUNT_ASSIGNABLE_PRINCIPALS_SQL)
        .bind(filter.kind)
        .bind(filter.email)
        .bind(filter.name)
        .bind(filter.role)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Count every assignable User and Service account by status, in one
/// statement.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn access_counts(conn: &mut TenantConn<'_>) -> Result<AccessCountsRow, sqlx::Error> {
    sqlx::query_as::<_, AccessCountsRow>(ACCESS_COUNTS_SQL)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Native plans of the directory enrichment over a large tenant.
#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::{Json, Uuid};
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{
        FIRST_ISSUERS_SQL, NAMED_PRINCIPAL_CHOICES_SQL, PRINCIPAL_ASSIGNMENTS_SQL,
        PRINCIPAL_CHOICES_SQL, TenantConn, list_principal_choices,
    };

    /// Every node of `plan`, parents before children.
    fn nodes(plan: &Value) -> Vec<&Value> {
        let mut found = vec![&plan[0]["Plan"]];
        let mut next = 0;
        while let Some(&node) = found.get(next) {
            found.extend(node["Plans"].as_array().into_iter().flatten());
            next += 1;
        }
        found
    }

    /// Every relation `plan` scans sequentially.
    fn seq_scans(plan: &Value) -> Vec<Value> {
        nodes(plan)
            .into_iter()
            .filter(|node| node["Node Type"] == "Seq Scan")
            .map(|node| node["Relation Name"].clone())
            .collect()
    }

    /// Under the tenant policy, with 20,000 analyzed Users and as many
    /// Service accounts beside another workspace's, the first page of
    /// choices and a later page read both tables only through their
    /// workspace-and-id index, and a full batch of 200 referenced ids only
    /// through their primary key. None sorts, or visits more rows of either
    /// table than one page holds, whether kept or filtered out. A batch named
    /// out of order and twice over still returns each User and Service account
    /// once, ordered by id and after any given position.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
    /// a plan reads a table another way or past its page, sorts, or returns
    /// other rows.
    #[tokio::test]
    async fn principal_choices_read_only_their_page() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id().as_uuid();
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        // Half of each table is another workspace's, interleaved by id.
        for statement in [
            "INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
             SELECT gen_random_uuid(), t, 'u' || g || '@plan.test', 'oidc', 'active'
               FROM generate_series(1, 20000) g, unnest(ARRAY[$1, $2]) t",
            "INSERT INTO wyrd.auth_service_accounts
                 (id, data_tenant_id, principal_kind, name, status, sub_principal_id,
                  act_principal_id)
             SELECT gen_random_uuid(), t, 'service', 's' || g, 'active', gen_random_uuid(),
                    gen_random_uuid()
               FROM generate_series(1, 20000) g, unnest(ARRAY[$1, $2]) t",
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .bind(tenant)
                .bind(Uuid::now_v7())
                .execute(&mut *seed)
                .await
                .expect("seed statement");
        }
        sqlx::query("RESET session_replication_role")
            .execute(&mut *seed)
            .await
            .expect("seeding restores foreign keys");
        drop(seed);
        sqlx::query("ANALYZE wyrd.auth_users, wyrd.auth_service_accounts")
            .execute(&superuser)
            .await
            .expect("analyze");

        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let mut referenced: Vec<Uuid> = sqlx::query_scalar(
            "(SELECT id FROM wyrd.auth_users LIMIT 100)
             UNION ALL
             (SELECT id FROM wyrd.auth_service_accounts WHERE principal_kind = 'service' LIMIT 100)",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("accounts list");
        let twice = [referenced.as_slice(), &referenced].concat();
        referenced.sort_unstable();
        for (after, expected) in [
            (None, referenced.as_slice()),
            (Some(referenced[99]), &referenced[100..]),
        ] {
            let named = list_principal_choices(&mut conn, Some(&twice), after, 201)
                .await
                .expect("the batch resolves");
            assert_eq!(
                named.iter().map(|choice| choice.id).collect::<Vec<_>>(),
                expected
            );
        }

        let middle = Uuid::from_u128(u128::MAX / 2);
        let by_workspace = [
            "auth_users_data_tenant_id_id_key",
            "auth_service_accounts_data_tenant_id_id_key",
        ];
        let by_id = ["auth_users_pkey", "auth_service_accounts_pkey"];
        let (page, batch) = (PRINCIPAL_CHOICES_SQL, NAMED_PRINCIPAL_CHOICES_SQL);
        for (sql, ids, after, limit, returned, expected) in [
            (page, None, None, 101_i64, 101.0, by_workspace),
            (page, None, Some(middle), 101, 101.0, by_workspace),
            (batch, Some(&referenced), None, 201, 200.0, by_id),
        ] {
            let explain = sqlx::query_as(AssertSqlSafe(format!(
                "EXPLAIN (ANALYZE, FORMAT JSON) {sql}"
            )));
            let explain = match ids {
                Some(ids) => explain.bind(ids),
                None => explain.bind(after),
            };
            let (Json(plan),): (Json<Value>,) = explain
                .bind(limit)
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("choices explain");
            let number = |node: &Value, field: &str| node[field].as_f64().unwrap_or_default();
            assert_eq!(
                number(&plan[0]["Plan"], "Actual Rows"),
                returned,
                "{plan:#}"
            );
            let mut indexes = Vec::new();
            for node in nodes(&plan) {
                let kind = node["Node Type"].as_str().expect("node type");
                assert!(!kind.contains("Sort"), "{plan:#}");
                if node["Relation Name"].is_null() {
                    continue;
                }
                indexes.push(node["Index Name"].as_str().unwrap_or(kind));
                // Rows are averaged per loop and rounded, so a loop counts as one at least.
                let visited = number(node, "Actual Loops")
                    * (number(node, "Actual Rows")
                        + number(node, "Rows Removed by Filter")
                        + number(node, "Rows Removed by Index Recheck"))
                    .max(1.0);
                assert!(visited <= 201.0, "{kind} visited {visited}: {plan:#}");
            }
            assert_eq!(indexes, expected, "{plan:#}");
        }
    }

    /// Under the tenant policy, with 60,000 analyzed bindings, 20,000 Group
    /// memberships and 20,000 linked identities of other accounts, the Roles
    /// and issuers of 100 displayed accounts read bindings, memberships and
    /// identities through their account and Group indexes, never by a
    /// sequential scan.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
    /// a plan scans one of those tables sequentially.
    #[tokio::test]
    async fn enrichment_reads_only_the_displayed_accounts() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id().as_uuid();
        let role = Uuid::now_v7();
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        for statement in [
            "INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions)
             VALUES ($2, $1, 'plan_reader', '[]')",
            "INSERT INTO wyrd.auth_role_bindings
                 (data_tenant_id, id, role_id, user_id, scope, source)
             SELECT $1, gen_random_uuid(), $2, gen_random_uuid(),
                    jsonb_build_object('analytics', gen_random_uuid()), 'direct'
               FROM generate_series(1, 40000)",
            "INSERT INTO wyrd.auth_role_bindings
                 (data_tenant_id, id, role_id, group_id, scope, source)
             SELECT $1, gen_random_uuid(), $2, gen_random_uuid(),
                    jsonb_build_object('analytics', gen_random_uuid()), 'direct'
               FROM generate_series(1, 20000)",
            "INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
             SELECT $1, gen_random_uuid(), gen_random_uuid() FROM generate_series(1, 20000)",
            "INSERT INTO wyrd.auth_user_identities
                 (data_tenant_id, issuer, subject, user_id)
             SELECT $1, 'https://idp.plan.test', g::text, gen_random_uuid()
               FROM generate_series(1, 20000) g",
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .bind(tenant)
                .bind(role)
                .execute(&mut *seed)
                .await
                .expect("seed statement");
        }
        sqlx::query("RESET session_replication_role")
            .execute(&mut *seed)
            .await
            .expect("seeding restores foreign keys");
        drop(seed);
        sqlx::query(
            "ANALYZE wyrd.auth_role_bindings, wyrd.auth_group_memberships, \
             wyrd.auth_user_identities, wyrd.auth_roles",
        )
        .execute(&superuser)
        .await
        .expect("analyze");

        let displayed: Vec<Uuid> = (0..100).map(|_| Uuid::now_v7()).collect();
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        for statement in [PRINCIPAL_ASSIGNMENTS_SQL, FIRST_ISSUERS_SQL] {
            let (Json(plan),): (Json<Value>,) =
                sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {statement}")))
                    .bind(&displayed)
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("enrichment explains");
            let scans = seq_scans(&plan);
            for table in [
                "auth_role_bindings",
                "auth_group_memberships",
                "auth_user_identities",
            ] {
                assert!(!scans.contains(&Value::from(table)), "{plan}");
            }
        }
    }
}

/// SQL-shape checks of the assignable-principal directory statements.
#[cfg(test)]
mod tests {
    use super::{
        ACCESS_COUNTS_SQL, ASSIGNABLE_PRINCIPAL_BY_ID_SQL, COUNT_ASSIGNABLE_PRINCIPALS_SQL,
        LIST_ASSIGNABLE_PRINCIPALS_SQL, NAMED_PRINCIPAL_CHOICES_SQL, PRINCIPAL_CHOICES_SQL,
    };

    /// Neither lookup, listing nor counting reaches deleted principals, the tenant
    /// administrator, or the `system` writer.
    ///
    /// # Panics
    /// Panics when a statement does not carry exactly two
    /// `status <> 'deleted'` guards or does not restrict rows to
    /// `principal_kind = 'service'`.
    #[test]
    fn directory_excludes_unassignable_principals() {
        for sql in [
            ASSIGNABLE_PRINCIPAL_BY_ID_SQL,
            LIST_ASSIGNABLE_PRINCIPALS_SQL,
            COUNT_ASSIGNABLE_PRINCIPALS_SQL,
            PRINCIPAL_CHOICES_SQL,
            NAMED_PRINCIPAL_CHOICES_SQL,
            ACCESS_COUNTS_SQL,
        ] {
            assert_eq!(sql.matches("status <> 'deleted'").count(), 2);
            assert!(sql.contains("principal_kind = 'service'"));
        }
    }
}
