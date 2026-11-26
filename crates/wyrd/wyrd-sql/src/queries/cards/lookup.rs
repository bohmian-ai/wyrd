//! Batch Card reads by exact identity and the Repository family listing,
//! each one statement.
#![deny(missing_docs)]
// raw-query grep allowlist: both reads append the caller's Card visibility
// predicate through QueryBuilder. Every statement runs on a TenantConn (RLS).

use sqlx::types::Json;
use sqlx::{FromRow, Postgres, QueryBuilder};
use uuid::Uuid;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;

use super::list::push_visible;
use super::registry_db_error;
use crate::row_types::cards::CardRow;
use crate::tenant_conn::TenantConn;

/// One live Card referencing a looked-up Card, as `(kind, name, version, uid)`.
pub type InboundSource = (String, String, String, Uuid);

/// One Card a [`lookup_cards`] matched, with its inbound sources when asked.
#[derive(Debug, Clone, FromRow)]
pub struct CardLookupRow {
    /// The Card row.
    #[sqlx(flatten)]
    pub card: CardRow,
    /// The live Cards pointing at this one as `(kind, name, version, uid)`,
    /// ordered by kind, name and version; `None` unless asked.
    pub inbound: Option<Json<Vec<InboundSource>>>,
}

/// Read every live Card named by `refs` or `uids` in one statement.
///
/// A ref matches its exact `kind`/`name`/`version` through the
/// `cards_identity_unique` index, and only the Card holding its UID when it
/// names one; a UID matches its primary key. Deleted, failed and expired
/// Cards, and Cards outside `visible`, are not returned. Each match appears
/// once, ordered by kind, name and version. `inbound` adds each Card's live
/// relationship sources in the same statement.
///
/// # Errors
/// Returns `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` when the read fails.
#[tracing::instrument(
    skip(conn, refs, uids, visible),
    fields(tenant_id = %conn.data_tenant_id(), refs = refs.len(), uids = uids.len(), inbound)
)]
pub async fn lookup_cards(
    conn: &mut TenantConn<'_>,
    refs: &[CardRef],
    uids: &[CardUid],
    inbound: bool,
    visible: Option<&[CardPermissionScope]>,
) -> Result<Vec<CardLookupRow>, WyrdError> {
    lookup_statement("", refs, uids, inbound, visible)
        .build_query_as::<CardLookupRow>()
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)
}

/// The [`lookup_cards`] statement, after `prefix` (empty, or `EXPLAIN`).
fn lookup_statement(
    prefix: &str,
    refs: &[CardRef],
    uids: &[CardUid],
    inbound: bool,
    visible: Option<&[CardPermissionScope]>,
) -> QueryBuilder<Postgres> {
    let kinds: Vec<String> = refs
        .iter()
        .map(|each| each.kind.wire_name().to_owned())
        .collect();
    let names: Vec<String> = refs
        .iter()
        .map(|each| each.name.as_str().to_owned())
        .collect();
    let versions: Vec<String> = refs
        .iter()
        .map(|each| each.version.as_str().to_owned())
        .collect();
    let ref_uids: Vec<Option<Uuid>> = refs
        .iter()
        .map(|each| each.uid.as_ref().map(CardUid::as_uuid))
        .collect();
    let uids: Vec<Uuid> = uids.iter().map(CardUid::as_uuid).collect();
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!("{prefix}{LOOKUP_HEAD}"));
    qb.push_bind(kinds)
        .push("::text[], ")
        .push_bind(names)
        .push("::text[], ")
        .push_bind(versions)
        .push("::text[], ")
        .push_bind(ref_uids)
        .push("::uuid[]) AS wanted(kind, name, version, uid) ")
        .push(
            "CROSS JOIN LATERAL (SELECT card_uid FROM wyrd.cards \
             WHERE kind = wanted.kind AND name = wanted.name AND version = wanted.version \
             AND status NOT IN ('deleted', 'failed', 'expired') LIMIT 1) c \
             WHERE wanted.uid IS NULL OR c.card_uid = wanted.uid \
             UNION SELECT card_uid FROM wyrd.cards \
             WHERE status NOT IN ('deleted', 'failed', 'expired') AND card_uid = ANY(",
        )
        .push_bind(uids)
        .push("::uuid[])) SELECT ")
        .push(LOOKUP_COLUMNS)
        .push(", CASE WHEN ")
        .push_bind(inbound)
        .push(LOOKUP_INBOUND);
    if let Some(visible) = visible {
        push_visible(&mut qb, visible);
    }
    qb.push(" ORDER BY kind, name, version");
    qb
}

/// The matched UIDs: each exact ref probes the identity index once (the
/// lateral `LIMIT 1` keeps a ref-by-ref probe however many Cards the tenant
/// holds; the unique index admits at most one live row), then UIDs probe
/// the primary key.
const LOOKUP_HEAD: &str = "WITH hit AS (SELECT c.card_uid FROM unnest(";

/// The Card row columns, qualified for the join with `hit`.
const LOOKUP_COLUMNS: &str = "card.card_uid, card.data_tenant_id, card.kind, card.name, \
     card.version, card.spec, card.spec_hash, card.artifact_hash, card.labels, \
     card.annotations, card.status, card.sub_principal_id, card.act_principal_id, \
     card.created_at, card.updated_at, card.card_blob_uri";

/// Each matched Card's live inbound sources, aggregated in the same
/// statement through `card_relationships_target_idx`.
const LOOKUP_INBOUND: &str = " THEN (SELECT coalesce(jsonb_agg(jsonb_build_array(\
     source.kind, source.name, source.version, source.card_uid) \
     ORDER BY source.kind, source.name, source.version, source.card_uid), '[]'::jsonb) \
     FROM wyrd.card_relationships relationship \
     JOIN wyrd.cards source ON source.data_tenant_id = relationship.data_tenant_id \
      AND source.card_uid = relationship.card_uid \
     WHERE relationship.target_uid = card.card_uid AND source.status <> 'deleted') END AS inbound \
     FROM hit JOIN wyrd.cards card USING (card_uid) WHERE TRUE";

/// One [`list_repositories`] page and the count it was drawn from.
#[derive(Debug, Clone)]
pub struct RepositoryListPage {
    /// At most `limit + 1` rows after the cursor, in listing order.
    pub rows: Vec<RepositoryListRow>,
    /// Every row before the filters and the cursor, so a page past the last
    /// row still reports it.
    pub total: i64,
}

/// One row of a [`list_repositories`] page.
#[derive(Debug, Clone)]
pub struct RepositoryListRow {
    /// Whether the row is a reachable repository no Card names.
    pub undeclared: bool,
    /// The row's position key: the family name, else the `owner/name`.
    pub sort_key: String,
    /// The family name of a declared row.
    pub name: Option<String>,
    /// The provider repository id.
    pub repository_id: Option<String>,
    /// The connected `owner/name`, when the connection reaches it.
    pub full_name: Option<String>,
    /// Non-deleted readable versions of the family.
    pub versions: i64,
    /// The family's selected version.
    pub selected_version: Option<String>,
    /// The selected version, else the semantically newest.
    pub opens: Option<String>,
    /// Bindings the selected version's spec declares.
    pub bindings: i64,
    /// `ready`, `inactive`, `none`, `unselected` or `undeclared`.
    pub readiness: String,
}

/// The statement's row: the count joined to an optional page row, absent
/// when the page is empty.
#[derive(FromRow)]
struct CountedRow {
    undeclared: Option<bool>,
    sort_key: Option<String>,
    name: Option<String>,
    repository_id: Option<String>,
    full_name: Option<String>,
    versions: Option<i64>,
    selected_version: Option<String>,
    opens: Option<String>,
    bindings: Option<i64>,
    readiness: Option<String>,
    total: i64,
}

/// Filters and page position of a [`list_repositories`] read.
#[derive(Debug, Clone, Default)]
pub struct RepositoryListQuery {
    /// Keep rows whose family name or `owner/name` contains this, ignoring case.
    pub query: Option<String>,
    /// Keep rows whose readiness is one of these.
    pub readiness: Option<Vec<&'static str>>,
    /// Keep the row of this provider repository id.
    pub repository_id: Option<String>,
    /// Keep rows the connection reaches.
    pub reachable: bool,
    /// List reachable repositories no visible Card names.
    pub undeclared: bool,
    /// Continue after this `(undeclared, sort_key)` position.
    pub after: Option<(bool, String)>,
    /// Page size; one more row is read to detect a next page.
    pub limit: u32,
    /// The Card families and exact versions the caller may read.
    pub visible: Option<Vec<CardPermissionScope>>,
}

/// List Repository families, then reachable undeclared repositories, in one
/// statement.
///
/// The tenant's installation repository array is expanded once and joined to
/// each family by provider id. A family's versions, selected version, newest
/// version, selected bindings and readiness are aggregated in SQL, the
/// filters apply before the `LIMIT`, and `total` counts every row before
/// the filters and the cursor. The count is joined to the page, so an empty
/// page still returns it. Families come first by name, then undeclared
/// repositories by `owner/name`. Returns at most `limit + 1` rows.
///
/// # Errors
/// Returns `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` when the read fails.
#[tracing::instrument(skip(conn, query), fields(tenant_id = %conn.data_tenant_id(), limit = query.limit))]
pub async fn list_repositories(
    conn: &mut TenantConn<'_>,
    query: &RepositoryListQuery,
) -> Result<RepositoryListPage, WyrdError> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "WITH reach AS (\
           SELECT r->>'repository_id' AS repository_id, min(r->>'full_name') AS full_name \
             FROM wyrd.github_installations g, jsonb_array_elements(g.repositories) r \
            GROUP BY 1), \
         family AS (\
           SELECT name, count(*) AS versions, \
                  (array_agg(version ORDER BY version_major DESC, version_minor DESC, \
                     version_patch DESC, version_is_prerelease, version DESC))[1] AS newest, \
                  min(version) FILTER (WHERE selected_at IS NOT NULL) AS selected_version, \
                  (array_agg(spec->>'repository_id' ORDER BY created_at))[1] AS repository_id, \
                  coalesce(max(jsonb_array_length(coalesce(spec->'verified_by', '[]'::jsonb))) \
                     FILTER (WHERE selected_at IS NOT NULL), 0)::bigint AS bindings \
             FROM wyrd.cards WHERE kind = 'Repository' AND status <> 'deleted'",
    );
    if let Some(visible) = &query.visible {
        push_visible(&mut qb, visible);
    }
    qb.push(
        " GROUP BY name), \
         entry AS (\
           SELECT false AS undeclared, f.name AS sort_key, f.name, f.repository_id, r.full_name, \
                  f.versions, f.selected_version, coalesce(f.selected_version, f.newest) AS opens, \
                  f.bindings \
             FROM family f LEFT JOIN reach r ON r.repository_id = f.repository_id \
           UNION ALL \
           SELECT true, coalesce(r.full_name, r.repository_id), NULL, r.repository_id, \
                  r.full_name, 0, NULL, NULL, 0 \
             FROM reach r WHERE ",
    );
    qb.push_bind(query.undeclared).push(
        " AND NOT EXISTS (SELECT 1 FROM family f WHERE f.repository_id = r.repository_id)), \
         graded AS (\
           SELECT *, CASE WHEN undeclared THEN 'undeclared' \
                          WHEN selected_version IS NULL THEN 'unselected' \
                          WHEN full_name IS NULL THEN 'inactive' \
                          WHEN bindings = 0 THEN 'none' ELSE 'ready' END AS readiness \
             FROM entry), \
         page AS (\
           SELECT undeclared, sort_key, name, repository_id, full_name, versions, \
                  selected_version, opens, bindings, readiness \
             FROM graded WHERE TRUE",
    );
    if let Some(text) = query.query.as_deref().filter(|text| !text.is_empty()) {
        qb.push(" AND strpos(lower(coalesce(name, '') || ' ' || coalesce(full_name, '')), lower(")
            .push_bind(text.to_owned())
            .push(")) > 0");
    }
    if let Some(readiness) = &query.readiness {
        qb.push(" AND readiness = ANY(")
            .push_bind(readiness.clone())
            .push("::text[])");
    }
    if let Some(id) = &query.repository_id {
        qb.push(" AND repository_id = ").push_bind(id.clone());
    }
    if query.reachable {
        qb.push(" AND full_name IS NOT NULL");
    }
    if let Some((undeclared, key)) = &query.after {
        qb.push(" AND (undeclared, sort_key) > (")
            .push_bind(*undeclared)
            .push(", ")
            .push_bind(key.clone())
            .push(")");
    }
    qb.push(" ORDER BY undeclared, sort_key LIMIT ")
        .push_bind(i64::from(query.limit) + 1)
        .push(
            ") SELECT page.*, counted.total \
               FROM (SELECT count(*) AS total FROM graded) counted \
               LEFT JOIN page ON TRUE ORDER BY page.undeclared, page.sort_key",
        );
    let counted = qb
        .build_query_as::<CountedRow>()
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;
    let total = counted.first().map_or(0, |row| row.total);
    let rows = counted
        .into_iter()
        .filter_map(|row| {
            Some(RepositoryListRow {
                undeclared: row.undeclared?,
                sort_key: row.sort_key?,
                name: row.name,
                repository_id: row.repository_id,
                full_name: row.full_name,
                versions: row.versions?,
                selected_version: row.selected_version,
                opens: row.opens,
                bindings: row.bindings?,
                readiness: row.readiness?,
            })
        })
        .collect();
    Ok(RepositoryListPage { rows, total })
}

#[cfg(test)]
mod pg_tests {
    use std::sync::{Mutex, OnceLock};
    use std::thread::ThreadId;

    use serde_json::Value;
    use sqlx::types::Json;
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, SubscriberExt as _};
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::{CardName, CardUid};
    use wyrd_spec::reference::CardRef;

    use super::{RepositoryListQuery, list_repositories, lookup_cards, lookup_statement};
    use crate::tenant_conn::TenantConn;

    /// Every statement sqlx executes in this binary, with its executing thread.
    ///
    /// Installed once as the global subscriber: a callsite caches one interest
    /// for the whole process, so a thread-scoped subscriber misses statements
    /// whose callsite another test's thread reached first.
    static STATEMENTS: OnceLock<&'static StatementCapture> = OnceLock::new();

    /// Global layer that records the summary of every sqlx statement.
    #[derive(Default)]
    struct StatementCapture(Mutex<Vec<(ThreadId, String)>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for &'static StatementCapture {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            /// Extracts the `summary` field of one sqlx statement event.
            struct Summary(Option<String>);
            impl Visit for Summary {
                fn record_str(&mut self, field: &Field, value: &str) {
                    if field.name() == "summary" {
                        self.0 = Some(value.to_owned());
                    }
                }
                fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "summary" {
                        self.0 = Some(format!("{value:?}").trim_matches('"').to_owned());
                    }
                }
            }
            if event.metadata().target() != "sqlx::query" {
                return;
            }
            let mut summary = Summary(None);
            event.record(&mut summary);
            if let Some(summary) = summary.0 {
                self.0
                    .lock()
                    .expect("statement log lock")
                    .push((std::thread::current().id(), summary));
            }
        }
    }

    /// Runs `work` and returns its output with the summaries of the
    /// statements it executed on this test's thread.
    ///
    /// # Panics
    /// Panics when another global subscriber is already installed.
    async fn capture<T>(work: impl Future<Output = T>) -> (T, Vec<String>) {
        let capture = STATEMENTS.get_or_init(|| {
            let capture: &'static StatementCapture = Box::leak(Box::default());
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(capture))
                .expect("install the statement capture");
            capture
        });
        let start = capture.0.lock().expect("statement log lock").len();
        let output = work.await;
        let thread = std::thread::current().id();
        let statements = capture.0.lock().expect("statement log lock")[start..]
            .iter()
            .filter(|(executed_on, _)| *executed_on == thread)
            .map(|(_, summary)| summary.clone())
            .collect();
        (output, statements)
    }

    /// Insert one Card row for the fixture tenant as the superuser,
    /// skipping foreign keys, and return its UID.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn seed(
        fixture: &PgFixture,
        kind: &str,
        name: &str,
        version: &str,
        status: &str,
        spec: Value,
    ) -> Uuid {
        let uid = Uuid::now_v7();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        sqlx::query(
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                                     status, sub_principal_id, act_principal_id)
             VALUES ($1, $2, $3, $4, $5, $6, 'h', $7, $1, $1)",
        )
        .bind(uid)
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(kind)
        .bind(name)
        .bind(version)
        .bind(Json(spec))
        .bind(status)
        .execute(&mut *seed)
        .await
        .expect("card seeds");
        seed.commit().await.expect("seed commits");
        uid
    }

    /// Run `sql` as the superuser.
    ///
    /// # Panics
    /// Panics when the statement fails.
    async fn superuser(fixture: &PgFixture, sql: &str) {
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(fixture.data_tenant_id().as_uuid())
            .execute(&mut *seed)
            .await
            .expect("superuser statement runs");
        seed.commit().await.expect("seed commits");
    }

    fn card_ref(kind: CardKind, name: &str, version: &str) -> CardRef {
        CardRef {
            kind,
            name: CardName::new(name).expect("name"),
            version: version.parse().expect("version"),
            uid: None,
        }
    }

    /// Refs and UIDs resolve together in one statement: each live match
    /// once, its inbound sources aggregated, deleted Cards, a ref whose UID
    /// names another Card and a family outside the reader's scope omitted.
    ///
    /// # Panics
    /// Panics when the fixture cannot start or a read returns other rows or
    /// statements.
    #[tokio::test]
    async fn lookup_reads_refs_and_uids_in_one_statement() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let spec = serde_json::json!({ "description": "checkout" });
        let svc = seed(
            &fixture,
            "Service",
            "checkout",
            "1.0.0",
            "active",
            spec.clone(),
        )
        .await;
        let other = seed(
            &fixture,
            "Service",
            "search",
            "2.0.0",
            "active",
            spec.clone(),
        )
        .await;
        seed(
            &fixture,
            "Service",
            "gone",
            "1.0.0",
            "deleted",
            spec.clone(),
        )
        .await;
        let agent = seed(
            &fixture,
            "Agent",
            "helper",
            "1.0.0",
            "active",
            serde_json::json!({}),
        )
        .await;
        let hidden = seed(
            &fixture,
            "Prompt",
            "secret",
            "1.0.0",
            "active",
            serde_json::json!({}),
        )
        .await;
        superuser(
            &fixture,
            &format!(
                "INSERT INTO wyrd.card_relationships (card_uid, data_tenant_id, target_kind, target_name, \
                   target_version, target_uid) VALUES ('{agent}', $1, 'Service', 'checkout', '1.0.0', '{svc}')"
            ),
        )
        .await;
        let refs = vec![
            card_ref(CardKind::Service, "checkout", "1.0.0"),
            card_ref(CardKind::Service, "gone", "1.0.0"),
            card_ref(CardKind::Service, "missing", "1.0.0"),
            CardRef {
                uid: Some(CardUid::from_uuid(svc).expect("uid")),
                ..card_ref(CardKind::Service, "search", "2.0.0")
            },
        ];
        let uids = vec![
            CardUid::from_uuid(svc).expect("uid"),
            CardUid::from_uuid(agent).expect("uid"),
            CardUid::from_uuid(hidden).expect("uid"),
        ];
        let visible = vec![
            CardPermissionScope::family(
                CardKind::Service,
                CardName::new("checkout").expect("name"),
            ),
            CardPermissionScope::family(CardKind::Service, CardName::new("search").expect("name")),
            CardPermissionScope::family(CardKind::Agent, CardName::new("helper").expect("name")),
        ];
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let (rows, statements) =
            capture(lookup_cards(&mut conn, &refs, &uids, true, Some(&visible))).await;
        let rows = rows.expect("lookup reads");
        assert_eq!(statements.len(), 1, "{statements:?}");
        let found: Vec<(String, Uuid)> = rows
            .iter()
            .map(|row| (row.card.name.clone(), row.card.card_uid))
            .collect();
        assert_eq!(
            found,
            vec![("helper".to_owned(), agent), ("checkout".to_owned(), svc)]
        );
        let inbound = rows[1].inbound.as_ref().expect("inbound asked").0.clone();
        assert_eq!(
            inbound,
            vec![(
                "Agent".to_owned(),
                "helper".to_owned(),
                "1.0.0".to_owned(),
                agent
            )]
        );
        assert!(
            !found.iter().any(|(_, uid)| *uid == other),
            "a ref naming another UID matches nothing"
        );

        let (rows, _) = capture(lookup_cards(&mut conn, &[], &uids, false, None)).await;
        let rows = rows.expect("unscoped lookup reads");
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.inbound.is_none()));
    }

    /// Every plan node of `plan`, depth first.
    fn nodes(plan: &Value) -> Vec<&Value> {
        let mut all = Vec::new();
        let mut stack = vec![&plan[0]["Plan"]];
        while let Some(node) = stack.pop() {
            all.push(node);
            stack.extend(node["Plans"].as_array().into_iter().flatten());
        }
        all
    }

    /// Over a tenant of 20,000 analyzed Cards, a lookup of refs and UIDs
    /// probes `cards_identity_unique` and the primary key and never scans
    /// the table.
    ///
    /// # Panics
    /// Panics when seeding or `EXPLAIN` fails, or the plan reads
    /// `wyrd.cards` sequentially or without either index.
    #[tokio::test]
    async fn lookup_probes_the_identity_and_primary_key_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        superuser(
            &fixture,
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                                     status, sub_principal_id, act_principal_id)
             SELECT gen_random_uuid(), $1, 'Service', 'svc-' || g, '1.0.0', '{}', 'h', 'active',
                    gen_random_uuid(), gen_random_uuid()
               FROM generate_series(1, 20000) AS g",
        )
        .await;
        superuser(&fixture, "ANALYZE wyrd.cards").await;
        let refs: Vec<CardRef> = (1..=600)
            .map(|index| card_ref(CardKind::Service, &format!("svc-{}", index * 30), "1.0.0"))
            .collect();
        let uids: Vec<CardUid> = (0..50)
            .map(|_| CardUid::from_uuid(Uuid::now_v7()).expect("uid"))
            .collect();
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let (Json(plan),): (Json<Value>,) =
            lookup_statement("EXPLAIN (FORMAT JSON) ", &refs, &uids, true, None)
                .build_query_as()
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("lookup explains");
        let nodes = nodes(&plan);
        assert!(
            !nodes
                .iter()
                .any(|node| node["Relation Name"] == "cards" && node["Node Type"] == "Seq Scan"),
            "{plan}"
        );
        let indexes: Vec<&str> = nodes
            .iter()
            .filter_map(|node| node["Index Name"].as_str())
            .collect();
        assert!(indexes.contains(&"cards_identity_unique"), "{plan}");
        assert!(
            indexes.contains(&"cards_pkey") || indexes.contains(&"cards_tenant_uid_unique"),
            "{plan}"
        );
    }

    /// Repository families, their selected policy, full name and bindings,
    /// and the reachable repositories no Card names arrive in one statement,
    /// filtered and paged in SQL.
    ///
    /// # Panics
    /// Panics when the fixture cannot start or a page returns other rows or
    /// statements.
    #[tokio::test]
    async fn repository_listing_joins_selection_access_and_bindings_in_one_statement() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let bound = serde_json::json!({ "repository_id": "1", "verified_by": [{}, {}] });
        seed(
            &fixture,
            "Repository",
            "web",
            "1.0.0",
            "active",
            bound.clone(),
        )
        .await;
        let selected = seed(
            &fixture,
            "Repository",
            "web",
            "1.1.0",
            "active",
            serde_json::json!({ "repository_id": "1", "verified_by": [{}] }),
        )
        .await;
        seed(&fixture, "Repository", "web", "2.0.0", "active", bound).await;
        seed(
            &fixture,
            "Repository",
            "api",
            "1.0.0",
            "active",
            serde_json::json!({ "repository_id": "2", "verified_by": [] }),
        )
        .await;
        seed(
            &fixture,
            "Repository",
            "lost",
            "1.0.0",
            "active",
            serde_json::json!({ "repository_id": "9" }),
        )
        .await;
        superuser(
            &fixture,
            &format!("UPDATE wyrd.cards SET selected_at = now(), selection_occurrence = card_uid WHERE card_uid = '{selected}'"),
        )
        .await;
        superuser(
            &fixture,
            "INSERT INTO wyrd.github_installations (data_tenant_id, connection_id, revision, host,
                                                    installation_id, repositories, connected_at)
             VALUES ($1, gen_random_uuid(), 1, 'github.com', 7,
                     '[{\"repository_id\": \"1\", \"full_name\": \"acme/web\"},
                       {\"repository_id\": \"3\", \"full_name\": \"acme/docs\"},
                       {\"repository_id\": \"4\", \"full_name\": \"acme/zeta\"}]', now())",
        )
        .await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let all = RepositoryListQuery {
            undeclared: true,
            limit: 50,
            ..RepositoryListQuery::default()
        };
        let (listing, statements) = capture(list_repositories(&mut conn, &all)).await;
        let listing = listing.expect("listing reads");
        let rows = &listing.rows;
        assert_eq!(statements.len(), 1, "{statements:?}");
        let shape: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.name.as_deref(),
                    row.full_name.as_deref(),
                    row.versions,
                    row.selected_version.as_deref(),
                    row.opens.as_deref(),
                    row.bindings,
                    row.readiness.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                (Some("api"), None, 1, None, Some("1.0.0"), 0, "unselected"),
                (Some("lost"), None, 1, None, Some("1.0.0"), 0, "unselected"),
                (
                    Some("web"),
                    Some("acme/web"),
                    3,
                    Some("1.1.0"),
                    Some("1.1.0"),
                    1,
                    "ready"
                ),
                (None, Some("acme/docs"), 0, None, None, 0, "undeclared"),
                (None, Some("acme/zeta"), 0, None, None, 0, "undeclared"),
            ]
        );
        assert_eq!(listing.total, 5);

        let page = RepositoryListQuery {
            limit: 2,
            ..all.clone()
        };
        let first = list_repositories(&mut conn, &page)
            .await
            .expect("first page")
            .rows;
        assert_eq!(first.len(), 3, "limit + 1 rows detect the next page");
        let last = &first[1];
        let after = RepositoryListQuery {
            after: Some((last.undeclared, last.sort_key.clone())),
            ..page.clone()
        };
        let second = list_repositories(&mut conn, &after)
            .await
            .expect("second page");
        assert_eq!(second.rows[0].name.as_deref(), Some("web"));
        assert_eq!(second.total, 5, "a later page reports the full count");

        let past = RepositoryListQuery {
            after: Some((true, "zzz".to_owned())),
            ..page.clone()
        };
        let (beyond, statements) = capture(list_repositories(&mut conn, &past)).await;
        let beyond = beyond.expect("a page past the last row");
        assert_eq!(statements.len(), 1, "{statements:?}");
        assert!(beyond.rows.is_empty());
        assert_eq!(
            beyond.total, 5,
            "a page past the last row reports the full count"
        );

        let declare = RepositoryListQuery {
            repository_id: Some("3".to_owned()),
            ..all.clone()
        };
        let one = list_repositories(&mut conn, &declare)
            .await
            .expect("one repository")
            .rows;
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].readiness, "undeclared");

        let searched = RepositoryListQuery {
            query: Some("ACME/W".to_owned()),
            ..all.clone()
        };
        let named = list_repositories(&mut conn, &searched)
            .await
            .expect("search")
            .rows;
        assert_eq!(
            named
                .iter()
                .map(|row| row.name.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("web")]
        );

        let inactive = RepositoryListQuery {
            readiness: Some(vec!["inactive", "none", "unselected"]),
            ..all.clone()
        };
        assert_eq!(
            list_repositories(&mut conn, &inactive)
                .await
                .expect("show")
                .rows
                .len(),
            2
        );

        let reachable = RepositoryListQuery {
            reachable: true,
            ..all.clone()
        };
        assert_eq!(
            list_repositories(&mut conn, &reachable)
                .await
                .expect("reachable")
                .rows
                .len(),
            3
        );

        let cards_only = RepositoryListQuery {
            undeclared: false,
            ..all.clone()
        };
        let declared = list_repositories(&mut conn, &cards_only)
            .await
            .expect("declared");
        assert_eq!(declared.rows.len(), 3);
        assert_eq!(declared.total, 3);

        let scoped = RepositoryListQuery {
            visible: Some(vec![CardPermissionScope::family(
                CardKind::Repository,
                CardName::new("api").expect("name"),
            )]),
            ..all
        };
        let visible = list_repositories(&mut conn, &scoped).await.expect("scoped");
        assert_eq!(
            visible
                .rows
                .iter()
                .map(|row| (row.name.as_deref(), row.full_name.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                (Some("api"), None),
                (None, Some("acme/docs")),
                (None, Some("acme/web")),
                (None, Some("acme/zeta"))
            ]
        );
    }

    /// 500 Repository families, each with its older version selected beside
    /// a newer one, page through in 50-row pages past the old 50-family and
    /// 500-version caps: each page is one statement, and every family keeps
    /// its selected version, full name and selected binding count.
    ///
    /// # Panics
    /// Panics when seeding fails or a page returns other rows or statements.
    #[tokio::test]
    async fn five_hundred_families_page_with_their_selected_older_versions() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        superuser(
            &fixture,
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                                     status, sub_principal_id, act_principal_id)
             SELECT gen_random_uuid(), $1, 'Repository', 'repo-' || lpad(g::text, 3, '0'), v.version,
                    jsonb_build_object('repository_id', g::text, 'verified_by', v.bindings), 'h',
                    'active', gen_random_uuid(), gen_random_uuid()
               FROM generate_series(1, 500) AS g,
                    (VALUES ('1.0.0', '[{}]'::jsonb), ('2.0.0', '[{}, {}]'::jsonb)) AS v(version, bindings)",
        )
        .await;
        superuser(
            &fixture,
            "UPDATE wyrd.cards SET selected_at = now(), selection_occurrence = card_uid
              WHERE data_tenant_id = $1 AND kind = 'Repository' AND version = '1.0.0'",
        )
        .await;
        superuser(
            &fixture,
            "INSERT INTO wyrd.github_installations (data_tenant_id, connection_id, revision, host,
                                                    installation_id, repositories, connected_at)
             SELECT $1, gen_random_uuid(), 1, 'github.com', 7,
                    jsonb_agg(jsonb_build_object('repository_id', g::text,
                                                 'full_name', 'acme/r' || lpad(g::text, 3, '0'))),
                    now()
               FROM generate_series(1, 500) AS g",
        )
        .await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let mut query = RepositoryListQuery {
            undeclared: true,
            limit: 50,
            ..RepositoryListQuery::default()
        };
        let mut rows = Vec::new();
        loop {
            let (page, statements) = capture(list_repositories(&mut conn, &query)).await;
            let page = page.expect("page reads");
            assert_eq!(statements.len(), 1, "{statements:?}");
            assert_eq!(page.total, 500);
            let mut page = page.rows;
            let more = page.len() > 50;
            page.truncate(50);
            let last = page.last().expect("a page has rows");
            query.after = Some((last.undeclared, last.sort_key.clone()));
            rows.extend(page);
            if !more {
                break;
            }
        }
        assert_eq!(rows.len(), 500);
        for (index, row) in rows.iter().enumerate() {
            let number = format!("{:03}", index + 1);
            assert_eq!(
                (
                    row.name.as_deref(),
                    row.full_name.as_deref(),
                    row.versions,
                    row.selected_version.as_deref(),
                    row.bindings,
                    row.readiness.as_str(),
                ),
                (
                    Some(format!("repo-{number}").as_str()),
                    Some(format!("acme/r{number}").as_str()),
                    2,
                    Some("1.0.0"),
                    1,
                    "ready"
                )
            );
        }
    }
}
