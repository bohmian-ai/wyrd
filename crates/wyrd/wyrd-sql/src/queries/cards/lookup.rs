//! Batch Card reads by exact identity and paged related Cards, each one
//! statement, and the Repository family listing as one page statement and
//! one count statement.
#![deny(missing_docs)]
// raw-query grep allowlist: every read appends the caller's Card visibility
// predicate through QueryBuilder. Every statement runs on a TenantConn (RLS).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::types::Json;
use sqlx::{FromRow, Postgres, QueryBuilder};
use uuid::Uuid;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::MAX_LOOKUP_INBOUND;

use super::list::{push_visible, push_visible_as};
use super::registry_db_error;
use crate::row_types::cards::CardRow;
use crate::tenant_conn::TenantConn;

/// One live Card referencing a looked-up Card, as `(kind, name, version, uid)`.
pub type InboundSource = (String, String, String, Uuid);

/// One Card a [`lookup_cards`] or [`related_cards`] read returned, with its
/// inbound sources when asked.
#[derive(Debug, Clone, FromRow)]
pub struct CardLookupRow {
    /// The Card row.
    #[sqlx(flatten)]
    pub card: CardRow,
    /// Up to [`MAX_LOOKUP_INBOUND`] + 1 live, visible Cards pointing at this
    /// one as `(kind, name, version, uid)`, each once, ordered by kind, name,
    /// version and UID; `None` unless asked. One row past the bound says more
    /// exist.
    pub inbound: Option<Json<Vec<InboundSource>>>,
}

/// Read every live Card named by `refs` or `uids` in one statement.
///
/// A ref matches its exact `kind`/`name`/`version` through the
/// `cards_identity_unique` index, and only the Card holding its UID when it
/// names one; a UID matches its primary key. Deleted, failed and expired
/// Cards, and Cards outside `visible`, are not returned. Each match appears
/// once, ordered by kind, name and version. `inbound` adds each Card's live,
/// visible relationship sources in the same statement, bounded as
/// [`CardLookupRow::inbound`] says.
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
        .push("::uuid[])) ");
    push_card_columns(&mut qb, inbound, visible);
    qb.push(" FROM hit JOIN wyrd.cards card USING (card_uid) WHERE TRUE");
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

/// Push `SELECT` and the [`CardLookupRow`] columns of the Card aliased
/// `card`: its row, then its first live sources inside `visible`, read in
/// order from `card_relationships_inbound_page`, when `inbound`, else `NULL`.
fn push_card_columns(
    qb: &mut QueryBuilder<Postgres>,
    inbound: bool,
    visible: Option<&[CardPermissionScope]>,
) {
    qb.push(
        "SELECT card.card_uid, card.data_tenant_id, card.kind, card.name, \
         card.version, card.spec, card.spec_hash, card.artifact_hash, card.labels, \
         card.annotations, card.status, card.sub_principal_id, card.act_principal_id, \
         card.created_at, card.updated_at, card.card_blob_uri, ",
    );
    if !inbound {
        qb.push("NULL::jsonb AS inbound");
        return;
    }
    qb.push(
        "(SELECT coalesce(jsonb_agg(jsonb_build_array(kind, name, version, card_uid) \
           ORDER BY kind, name, version, card_uid), '[]'::jsonb) \
         FROM (SELECT relationship.source_kind AS kind, relationship.source_name AS name, \
             relationship.source_version AS version, relationship.card_uid \
           FROM wyrd.card_relationships relationship \
           JOIN wyrd.cards source ON source.data_tenant_id = relationship.data_tenant_id \
            AND source.card_uid = relationship.card_uid \
          WHERE relationship.target_uid = card.card_uid \
            AND source.status NOT IN ('deleted', 'failed', 'expired')",
    );
    if let Some(visible) = visible {
        push_visible_as(qb, "source.", visible);
    }
    qb.push(
        " ORDER BY relationship.source_kind, relationship.source_name, \
         relationship.source_version, relationship.card_uid LIMIT ",
    )
    .push_bind(i64::from(MAX_LOOKUP_INBOUND) + 1)
    .push(") sources) AS inbound");
}

/// The Cards one stored-object listing may name, and where its history starts.
#[derive(Debug, Clone)]
pub struct ObjectOwners {
    /// When the tenant's SYSTEM principal was created, which is with the
    /// tenant and before any object it stored.
    pub since: DateTime<Utc>,
    /// The live Cards by UID.
    pub cards: HashMap<CardUid, CardRef>,
}

/// Read the tenant's start and its live Cards named by `uids`, or every one
/// inside `visible` when `uids` is `None`, in one statement; neither names
/// no Card. `None` when the tenant has no SYSTEM principal.
///
/// # Errors
/// Returns `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` when the read or a stored
/// row's decoding fails.
#[tracing::instrument(skip_all, fields(tenant_id = %conn.data_tenant_id(), scoped = visible.is_some()))]
pub async fn object_owners(
    conn: &mut TenantConn<'_>,
    uids: Option<&[CardUid]>,
    visible: Option<&[CardPermissionScope]>,
) -> Result<Option<ObjectOwners>, WyrdError> {
    let rows = owners_statement("", uids, visible)
        .build_query_as::<OwnerRow>()
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;
    let Some(since) = rows.first().map(|row| row.since) else {
        return Ok(None);
    };
    let cards = rows
        .into_iter()
        .filter_map(|row| Some((row.card_uid?, row.kind?, row.name?, row.version?)))
        .map(|(uid, kind, name, version)| {
            let uid = CardUid::from_uuid(uid).map_err(registry_db_error)?;
            let card = serde_json::from_value(serde_json::json!({
                "kind": kind, "name": name, "version": version, "uid": uid,
            }))
            .map_err(registry_db_error)?;
            Ok((uid, card))
        })
        .collect::<Result<_, WyrdError>>()?;
    Ok(Some(ObjectOwners { since, cards }))
}

/// One [`object_owners`] row: the tenant's start beside one Card, whose
/// columns are null when none matched.
#[derive(Debug, FromRow)]
struct OwnerRow {
    /// When the tenant's SYSTEM principal was created.
    since: DateTime<Utc>,
    /// The Card's UID.
    card_uid: Option<Uuid>,
    /// The Card's stored kind name.
    kind: Option<String>,
    /// The Card's name.
    name: Option<String>,
    /// The Card's exact version.
    version: Option<String>,
}

/// The [`object_owners`] statement, after `prefix` (empty, or `EXPLAIN`).
fn owners_statement(
    prefix: &str,
    uids: Option<&[CardUid]>,
    visible: Option<&[CardPermissionScope]>,
) -> QueryBuilder<Postgres> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
        "{prefix}SELECT account.created_at AS since, card.card_uid, card.kind, card.name, \
         card.version FROM wyrd.auth_service_accounts account LEFT JOIN wyrd.cards card \
         ON card.status NOT IN ('deleted', 'failed', 'expired')"
    ));
    if let Some(uids) = uids {
        let uids: Vec<Uuid> = uids.iter().map(CardUid::as_uuid).collect();
        qb.push(" AND card.card_uid = ANY(")
            .push_bind(uids)
            .push("::uuid[])");
    }
    if uids.is_none() || visible.is_some() {
        push_visible_as(&mut qb, "card.", visible.unwrap_or_default());
    }
    qb.push(" WHERE account.principal_kind = 'system' AND account.status = 'active'");
    qb
}

/// The position and filters of one [`related_cards`] page.
#[derive(Debug, Clone)]
pub struct RelatedQuery<'a> {
    /// The exact Card whose relationships are followed.
    pub card: &'a CardRef,
    /// Follow edges pointing at `card` (`true`) or out of it.
    pub inbound: bool,
    /// Keep related Cards of these kinds; every kind when empty.
    pub kinds: &'a [CardKind],
    /// Add each related Card's own inbound sources.
    pub with_inbound: bool,
    /// Continue after this `(kind, name, version, uid)` position.
    pub after: Option<InboundSource>,
    /// Page size; one more row is read to detect a next page.
    pub limit: u32,
    /// The Card families and exact versions the caller may read.
    pub visible: Option<&'a [CardPermissionScope]>,
}

/// Read one page of the live Cards related to one exact Card in one
/// statement.
///
/// The root is matched as [`lookup_cards`] matches a ref, inside `visible`;
/// an absent or hidden root relates to nothing. Its edges are read as one
/// keyset range in the related Card's (kind, name, version, UID) order,
/// which each edge stores: inbound through `card_relationships_inbound_page`,
/// outbound through `card_relationships_identity_unique`. `kinds` and
/// `after` bound that range, so a page reads its own rows and no sort runs
/// over the root's other edges. Each edge's live Card inside `visible` is
/// joined by UID; an edge names one source and target pair at most once.
/// Returns at most `limit + 1` rows.
///
/// # Errors
/// Returns `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` when the read fails.
#[tracing::instrument(
    skip(conn, query),
    fields(tenant_id = %conn.data_tenant_id(), inbound = query.inbound, limit = query.limit)
)]
pub async fn related_cards(
    conn: &mut TenantConn<'_>,
    query: &RelatedQuery<'_>,
) -> Result<Vec<CardLookupRow>, WyrdError> {
    related_statement("", query)
        .build_query_as::<CardLookupRow>()
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)
}

/// The [`related_cards`] statement, after `prefix` (empty, or `EXPLAIN`).
fn related_statement(prefix: &str, query: &RelatedQuery<'_>) -> QueryBuilder<Postgres> {
    let card = query.card;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
        "{prefix}WITH root AS (SELECT card_uid FROM wyrd.cards WHERE kind = "
    ));
    qb.push_bind(card.kind.wire_name())
        .push(" AND name = ")
        .push_bind(card.name.as_str().to_owned())
        .push(" AND version = ")
        .push_bind(card.version.as_str().to_owned())
        .push(" AND status NOT IN ('deleted', 'failed', 'expired')");
    if let Some(uid) = &card.uid {
        qb.push(" AND card_uid = ").push_bind(uid.as_uuid());
    }
    if let Some(visible) = query.visible {
        push_visible(&mut qb, visible);
    }
    // The edge columns naming the related Card: its kind, name and version,
    // then its UID, in page order.
    let (end, related, identity) = if query.inbound {
        ("target_uid", "card_uid", "source")
    } else {
        ("card_uid", "target_uid", "target")
    };
    qb.push(" LIMIT 1) ");
    push_card_columns(&mut qb, query.with_inbound, query.visible);
    qb.push(format!(
        " FROM wyrd.card_relationships relationship \
         JOIN wyrd.cards card ON card.card_uid = relationship.{related} \
         WHERE relationship.{end} = (SELECT card_uid FROM root) \
           AND relationship.relation_kind = 'outbound' \
           AND card.status NOT IN ('deleted', 'failed', 'expired')"
    ));
    if !query.kinds.is_empty() {
        let kinds: Vec<&str> = query.kinds.iter().map(CardKind::wire_name).collect();
        qb.push(format!(" AND relationship.{identity}_kind = ANY("))
            .push_bind(kinds)
            .push("::text[])");
    }
    if let Some(visible) = query.visible {
        push_visible_as(&mut qb, "card.", visible);
    }
    let key = format!(
        "relationship.{identity}_kind, relationship.{identity}_name, \
         relationship.{identity}_version, relationship.{related}"
    );
    if let Some((kind, name, version, uid)) = &query.after {
        qb.push(format!(" AND ({key}) > ("))
            .push_bind(kind.clone())
            .push(", ")
            .push_bind(name.clone())
            .push(", ")
            .push_bind(version.clone())
            .push(", ")
            .push_bind(*uid)
            .push(")");
    }
    qb.push(format!(" ORDER BY {key} LIMIT "))
        .push_bind(i64::from(query.limit) + 1);
    qb
}

/// One [`list_repositories`] page and the count of the rows it pages.
#[derive(Debug, Clone)]
pub struct RepositoryListPage {
    /// At most `limit + 1` rows after the cursor, in listing order.
    pub rows: Vec<RepositoryListRow>,
    /// Every row the filters keep, across pages: the cursor does not change
    /// it, so a page past the last row still reports it.
    pub total: i64,
}

/// One row of a [`list_repositories`] page.
#[derive(Debug, Clone, FromRow)]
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
    /// The selected version, else the highest SemVer precedence.
    pub opens: Option<String>,
    /// Bindings the selected version's spec declares.
    pub bindings: i64,
    /// `ready`, `inactive`, `none`, `unselected` or `undeclared`.
    pub readiness: String,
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

/// List Repository families, then reachable undeclared repositories: one
/// page statement and one count statement over the same filtered rows.
///
/// The tenant's installation repository array is expanded once and joined to
/// each family by provider id. A family's readable versions, selected
/// version, highest-precedence version, selected bindings and readiness are
/// computed in SQL, and the filters apply before the `LIMIT`. The count
/// covers every row the filters keep, ignoring the cursor. Families come
/// first by name, then undeclared repositories by `owner/name`. Returns at
/// most `limit + 1` rows.
///
/// # Errors
/// Returns `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` when a read fails.
#[tracing::instrument(skip(conn, query), fields(tenant_id = %conn.data_tenant_id(), limit = query.limit))]
pub async fn list_repositories(
    conn: &mut TenantConn<'_>,
    query: &RepositoryListQuery,
) -> Result<RepositoryListPage, WyrdError> {
    let mut page = repository_rows(query);
    page.push(
        " SELECT undeclared, sort_key, name, repository_id, full_name, versions, \
                selected_version, opens, bindings, readiness FROM filtered",
    );
    if let Some((undeclared, key)) = &query.after {
        page.push(" WHERE (undeclared, sort_key) > (")
            .push_bind(*undeclared)
            .push(", ")
            .push_bind(key.clone())
            .push(")");
    }
    page.push(" ORDER BY undeclared, sort_key LIMIT ")
        .push_bind(i64::from(query.limit) + 1);
    let rows = page
        .build_query_as::<RepositoryListRow>()
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;
    let mut counted = repository_rows(query);
    counted.push(" SELECT count(*) FROM filtered");
    let (total,): (i64,) = counted
        .build_query_as()
        .fetch_one(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;
    Ok(RepositoryListPage { rows, total })
}

/// The `WITH` clause naming `filtered`: every Repository row `query`'s
/// visibility and filters keep, before its cursor.
fn repository_rows(query: &RepositoryListQuery) -> QueryBuilder<Postgres> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "WITH reach AS (\
           SELECT r->>'repository_id' AS repository_id, min(r->>'full_name') AS full_name \
             FROM wyrd.github_installations g, jsonb_array_elements(g.repositories) r \
            GROUP BY 1), \
         version AS (\
           SELECT name, version, version_precedence, card_uid, created_at, selected_at, \
                  spec->>'repository_id' AS repository_id, \
                  jsonb_array_length(coalesce(spec->'verified_by', '[]'::jsonb)) AS bindings \
             FROM wyrd.cards WHERE kind = 'Repository' AND status <> 'deleted'",
    );
    if let Some(visible) = &query.visible {
        push_visible(&mut qb, visible);
    }
    qb.push(
        "), \
         family AS (\
           SELECT name, count(*) AS versions, \
                  min(version) FILTER (WHERE selected_at IS NOT NULL) AS selected_version, \
                  coalesce(max(bindings) FILTER (WHERE selected_at IS NOT NULL), 0)::bigint \
                    AS bindings \
             FROM version GROUP BY name), \
         highest AS (\
           SELECT DISTINCT ON (name) name, version \
             FROM version ORDER BY name, version_precedence DESC, card_uid DESC), \
         identity AS (\
           SELECT DISTINCT ON (name) name, repository_id \
             FROM version ORDER BY name, created_at, card_uid), \
         entry AS (\
           SELECT false AS undeclared, f.name AS sort_key, f.name, i.repository_id, r.full_name, \
                  f.versions, f.selected_version, coalesce(f.selected_version, h.version) AS opens, \
                  f.bindings \
             FROM family f JOIN highest h USING (name) JOIN identity i USING (name) \
             LEFT JOIN reach r ON r.repository_id = i.repository_id \
           UNION ALL \
           SELECT true, coalesce(r.full_name, r.repository_id), NULL, r.repository_id, \
                  r.full_name, 0, NULL, NULL, 0 \
             FROM reach r WHERE ",
    );
    qb.push_bind(query.undeclared).push(
        " AND NOT EXISTS (SELECT 1 FROM version v WHERE v.repository_id = r.repository_id)), \
         graded AS (\
           SELECT *, CASE WHEN undeclared THEN 'undeclared' \
                          WHEN selected_version IS NULL THEN 'unselected' \
                          WHEN full_name IS NULL THEN 'inactive' \
                          WHEN bindings = 0 THEN 'none' ELSE 'ready' END AS readiness \
             FROM entry), \
         filtered AS (SELECT * FROM graded WHERE TRUE",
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
    qb.push(")");
    qb
}

#[cfg(test)]
pub(super) mod pg_tests {
    use std::sync::{Mutex, OnceLock};
    use std::thread::ThreadId;

    use serde_json::Value;
    use sqlx::types::Json;
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, SubscriberExt as _};
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::{PgFixture, plan_nodes};
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::{CardName, CardUid};
    use wyrd_spec::reference::CardRef;

    use super::{
        InboundSource, RelatedQuery, RepositoryListQuery, list_repositories, lookup_cards,
        lookup_statement, object_owners, owners_statement, related_cards, related_statement,
    };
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
    pub(crate) async fn capture<T>(work: impl Future<Output = T>) -> (T, Vec<String>) {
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
    pub(crate) async fn seed(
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
    pub(crate) async fn superuser(fixture: &PgFixture, sql: &str) {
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
        let spy = seed(
            &fixture,
            "Agent",
            "spy",
            "1.0.0",
            "active",
            serde_json::json!({}),
        )
        .await;
        superuser(
            &fixture,
            &format!(
                "INSERT INTO wyrd.card_relationships (card_uid, data_tenant_id, target_kind, target_name, \
                   target_version, target_uid, source_kind, source_name, source_version) \
                 VALUES ('{agent}', $1, 'Service', 'checkout', '1.0.0', '{svc}', 'Agent', 'helper', '1.0.0'), \
                   ('{spy}', $1, 'Service', 'checkout', '1.0.0', '{svc}', 'Agent', 'spy', '1.0.0')"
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

        // An unscoped reader sees the hidden source the scoped reader did not.
        let checkout = [CardUid::from_uuid(svc).expect("uid")];
        let (rows, _) = capture(lookup_cards(&mut conn, &[], &checkout, true, None)).await;
        let rows = rows.expect("unscoped inbound lookup reads");
        let sources: Vec<Uuid> = rows[0]
            .inbound
            .as_ref()
            .expect("inbound asked")
            .0
            .iter()
            .map(|source| source.3)
            .collect();
        assert_eq!(sources, vec![agent, spy]);
    }

    /// Seed `count` active Cards of `kind` named `{prefix}-0000` onward, each
    /// with an edge to `target`, and return their UIDs in name order. Each
    /// UID is random with the version-7 nibble, as Card UIDs are.
    ///
    /// # Panics
    /// Panics when the inserts fail.
    async fn seed_sources(
        fixture: &PgFixture,
        kind: &str,
        prefix: &str,
        count: i32,
        target: Uuid,
    ) -> Vec<Uuid> {
        superuser(
            fixture,
            &format!(
                "WITH source AS (INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, \
                   spec_hash, status, sub_principal_id, act_principal_id) \
                 SELECT overlay(gen_random_uuid()::text placing '7' from 15 for 1)::uuid, $1, '{kind}', format('{prefix}-%s', lpad(i::text, 4, '0')), '1.0.0', \
                   '{{}}'::jsonb, 'h', 'active', gen_random_uuid(), gen_random_uuid() \
                 FROM generate_series(0, {count} - 1) i RETURNING card_uid, kind, name, version) \
                 INSERT INTO wyrd.card_relationships (card_uid, data_tenant_id, target_kind, target_name, \
                   target_version, target_uid, source_kind, source_name, source_version) \
                 SELECT source.card_uid, $1, target.kind, target.name, target.version, target.card_uid, \
                   source.kind, source.name, source.version \
                 FROM source, wyrd.cards target WHERE target.card_uid = '{target}'"
            ),
        )
        .await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let uids: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT card_uid FROM wyrd.cards WHERE kind = $1 AND name LIKE $2 ORDER BY name",
        )
        .bind(kind)
        .bind(format!("{prefix}-%"))
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("sources read back");
        uids.into_iter().map(|(uid,)| uid).collect()
    }

    /// The first page of `query` from the start, then every continuation
    /// after its last row, each page one statement of at most 51 rows.
    ///
    /// # Panics
    /// Panics when a read fails or a page runs other than one statement.
    async fn every_page(
        conn: &mut TenantConn<'_>,
        query: RelatedQuery<'_>,
    ) -> Vec<Vec<super::CardLookupRow>> {
        let mut pages = Vec::new();
        let mut after: Option<InboundSource> = None;
        loop {
            let (rows, statements) = capture(related_cards(
                conn,
                &RelatedQuery {
                    after: after.clone(),
                    ..query.clone()
                },
            ))
            .await;
            let mut rows = rows.expect("related page reads");
            assert_eq!(
                statements.len(),
                1,
                "one statement per page: {statements:?}"
            );
            assert!(
                rows.len() <= 51,
                "a page reads at most one row past its limit"
            );
            let more = rows.len() > 50;
            rows.truncate(50);
            after = rows.last().map(|row| {
                (
                    row.card.kind.clone(),
                    row.card.name.clone(),
                    row.card.version.clone(),
                    row.card.card_uid,
                )
            });
            pages.push(rows);
            if !more {
                return pages;
            }
        }
    }

    /// More than 1,000 Cards related to one Prompt page in one statement
    /// each: every source once in order with no replay, another version's
    /// sources apart, a high-degree source's
    /// own inbound refs bounded, and scoped, hidden and missing roots and
    /// kind filters honoured.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding fails, or a page
    /// returns other rows or statements.
    #[tokio::test]
    async fn related_cards_page_every_relation_in_one_statement_each() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let root = seed(
            &fixture,
            "Prompt",
            "root",
            "1.0.0",
            "active",
            serde_json::json!({}),
        )
        .await;
        let newer = seed(
            &fixture,
            "Prompt",
            "root",
            "2.0.0",
            "active",
            serde_json::json!({}),
        )
        .await;
        let agents = seed_sources(&fixture, "Agent", "agent", 1001, root).await;
        let pinned_newer = seed_sources(&fixture, "Agent", "later", 1, newer).await;
        // 120 Services referencing the first Agent.
        let services = seed_sources(&fixture, "Service", "service", 120, agents[0]).await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let prompt = card_ref(CardKind::Prompt, "root", "1.0.0");
        let inbound = RelatedQuery {
            card: &prompt,
            inbound: true,
            kinds: &[CardKind::Agent],
            with_inbound: true,
            after: None,
            limit: 50,
            visible: None,
        };

        let pages = every_page(&mut conn, inbound.clone()).await;
        assert_eq!(pages.len(), 21);
        let read: Vec<Uuid> = pages
            .iter()
            .flatten()
            .map(|row| row.card.card_uid)
            .collect();
        assert_eq!(
            read, agents,
            "every source once, in order, no page replayed"
        );
        assert!(
            !read.contains(&pinned_newer[0]),
            "another version's source is not related"
        );
        let hub = pages[0][0]
            .inbound
            .as_ref()
            .expect("inbound asked")
            .0
            .clone();
        assert_eq!(
            hub.len(),
            51,
            "a high-degree source reads one ref past the bound"
        );
        assert_eq!(
            hub.iter().map(|source| source.3).collect::<Vec<_>>(),
            services[..51]
        );

        // Outbound from an Agent reaches its exact Prompt; a kind filter keeps only its kinds.
        let agent = card_ref(CardKind::Agent, "agent-0000", "1.0.0");
        let (rows, _) = capture(related_cards(
            &mut conn,
            &RelatedQuery {
                card: &agent,
                inbound: false,
                kinds: &[],
                with_inbound: false,
                ..inbound.clone()
            },
        ))
        .await;
        let rows = rows.expect("outbound reads");
        assert_eq!(
            rows.iter().map(|row| row.card.card_uid).collect::<Vec<_>>(),
            vec![root]
        );
        assert!(rows[0].inbound.is_none());
        let (rows, _) = capture(related_cards(
            &mut conn,
            &RelatedQuery {
                kinds: &[CardKind::Service],
                ..inbound.clone()
            },
        ))
        .await;
        assert!(rows.expect("filtered reads").is_empty());

        // A reader scoped to the Prompt family and one exact Agent sees only that Agent; a hidden or missing root relates to nothing.
        let second = CardRef {
            uid: Some(CardUid::from_uuid(agents[1]).expect("uid")),
            ..card_ref(CardKind::Agent, "agent-0001", "1.0.0")
        };
        let scoped = vec![
            CardPermissionScope::family(CardKind::Prompt, CardName::new("root").expect("name")),
            CardPermissionScope::exact(&second, CardUid::from_uuid(agents[1]).expect("uid")),
        ];
        let (rows, _) = capture(related_cards(
            &mut conn,
            &RelatedQuery {
                visible: Some(&scoped),
                ..inbound.clone()
            },
        ))
        .await;
        assert_eq!(
            rows.expect("scoped reads")
                .iter()
                .map(|row| row.card.card_uid)
                .collect::<Vec<_>>(),
            vec![agents[1]]
        );
        let agents_only = vec![CardPermissionScope::family(
            CardKind::Agent,
            CardName::new("agent-0001").expect("name"),
        )];
        let (rows, _) = capture(related_cards(
            &mut conn,
            &RelatedQuery {
                visible: Some(&agents_only),
                ..inbound.clone()
            },
        ))
        .await;
        assert!(rows.expect("hidden root reads").is_empty());
        let missing = card_ref(CardKind::Prompt, "root", "9.9.9");
        let (rows, _) = capture(related_cards(
            &mut conn,
            &RelatedQuery {
                card: &missing,
                ..inbound.clone()
            },
        ))
        .await;
        assert!(rows.expect("missing root reads").is_empty());
    }

    /// Roots with 0, 1, 50 and 51 related Cards read that many rows on
    /// their first page, so only the 51st says another page exists, and its
    /// continuation holds the last one.
    ///
    /// # Panics
    /// Panics when the fixture cannot start or a page reads other rows.
    #[tokio::test]
    async fn related_cards_bound_pages_of_zero_one_fifty_and_fifty_one() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let mut conn_roots = Vec::new();
        for count in [0, 1, 50, 51] {
            let name = format!("root-{count}");
            let root = seed(
                &fixture,
                "Prompt",
                &name,
                "1.0.0",
                "active",
                serde_json::json!({}),
            )
            .await;
            seed_sources(&fixture, "Agent", &format!("agent{count}"), count, root).await;
            conn_roots.push((count, name));
        }
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        for (count, name) in conn_roots {
            let prompt = card_ref(CardKind::Prompt, &name, "1.0.0");
            let query = RelatedQuery {
                card: &prompt,
                inbound: true,
                kinds: &[],
                with_inbound: false,
                after: None,
                limit: 50,
                visible: None,
            };
            let pages = every_page(&mut conn, query).await;
            let sizes: Vec<usize> = pages.iter().map(Vec::len).collect();
            let expected = if count == 51 {
                vec![50, 1]
            } else {
                vec![usize::try_from(count).expect("a count is not negative")]
            };
            assert_eq!(sizes, expected, "{count} related Cards");
        }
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
        let nodes = plan_nodes(&plan);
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

    /// Over a tenant of 20,000 analyzed Cards, naming a listing's owners by
    /// UID or by granted family is one statement probing an index, never a
    /// scan, and returns only those Cards; naming none still returns the
    /// tenant's start.
    ///
    /// # Panics
    /// Panics when seeding or `EXPLAIN` fails, a plan scans the Cards, or
    /// another Card is returned.
    #[tokio::test]
    async fn object_owners_probe_an_index_and_name_only_the_asked_cards() {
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
        let named = seed(
            &fixture,
            "Agent",
            "owner",
            "1.0.0",
            "active",
            serde_json::json!({}),
        )
        .await;
        let deleted = seed(
            &fixture,
            "Agent",
            "owner",
            "2.0.0",
            "deleted",
            serde_json::json!({}),
        )
        .await;
        superuser(&fixture, "ANALYZE wyrd.cards").await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let uids = [named, deleted].map(|uid| CardUid::from_uuid(uid).expect("uid"));
        let family = [CardPermissionScope::Family {
            kind: CardKind::Agent,
            name: CardName::new("owner").expect("name"),
        }];
        for (uids, visible, cards) in [
            (Some(&uids[..]), None, 1),
            (None, Some(&family[..]), 1),
            (Some(&[][..]), None, 0),
        ] {
            let (Json(plan),): (Json<Value>,) =
                owners_statement("EXPLAIN (FORMAT JSON) ", uids, visible)
                    .build_query_as()
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("owners explain");
            assert!(
                probed_indexes(&plan)
                    .iter()
                    .any(|index| index.starts_with("cards_")),
                "{plan}"
            );
            let (owners, statements) = capture(object_owners(&mut conn, uids, visible)).await;
            let owners = owners.expect("owners read").expect("a SYSTEM principal");
            assert_eq!(statements.len(), 1, "{statements:?}");
            let found: Vec<_> = owners.cards.values().map(ToString::to_string).collect();
            assert_eq!(found.len(), cards, "{found:?}");
            assert!(
                found.iter().all(|card| card.contains("owner@1.0.0")),
                "{found:?}"
            );
        }
    }

    /// The index names `plan` probes, after asserting it reads neither
    /// `wyrd.cards` nor `wyrd.card_relationships` sequentially.
    ///
    /// # Panics
    /// Panics when the plan scans either table sequentially.
    fn probed_indexes(plan: &Value) -> Vec<&str> {
        let nodes = plan_nodes(plan);
        assert!(
            !nodes.iter().any(|node| node["Node Type"] == "Seq Scan"
                && (node["Relation Name"] == "cards"
                    || node["Relation Name"] == "card_relationships")),
            "{plan}"
        );
        nodes
            .iter()
            .filter_map(|node| node["Index Name"].as_str())
            .collect()
    }

    /// Over a tenant of 20,000 analyzed Data Cards, the Card read by
    /// reference and by UID probes one index whatever the Card's fan-in, and
    /// a Data Card's Verifier pages, first and continuation, are one range of
    /// `card_relationships_inbound_page` with no sort: the page reads the
    /// same 51 edges whether the Card has 1,121 edges or 10,000.
    ///
    /// # Panics
    /// Panics when seeding or `EXPLAIN` fails, or a plan scans a table
    /// sequentially, sorts, misses its index or reads other rows.
    #[tokio::test]
    async fn card_read_and_verifier_pages_probe_their_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        superuser(
            &fixture,
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                                     status, sub_principal_id, act_principal_id)
             SELECT gen_random_uuid(), $1, 'Data', 'data-' || g, '1.0.0', '{}', 'h', 'active',
                    gen_random_uuid(), gen_random_uuid()
               FROM generate_series(1, 20000) AS g",
        )
        .await;
        let data = seed(
            &fixture,
            "Data",
            "orders",
            "1.0.0",
            "active",
            serde_json::json!({}),
        )
        .await;
        let other = seed(
            &fixture,
            "Data",
            "events",
            "1.0.0",
            "active",
            serde_json::json!({}),
        )
        .await;
        seed_sources(&fixture, "Agent", "agent", 1001, data).await;
        let verifiers = seed_sources(&fixture, "Verifier", "verifier", 120, data).await;
        seed_sources(&fixture, "Agent", "elsewhere", 9880, other).await;
        let checks = seed_sources(&fixture, "Verifier", "check", 120, other).await;
        superuser(&fixture, "ANALYZE wyrd.cards").await;
        superuser(&fixture, "ANALYZE wyrd.card_relationships").await;
        let explain = "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) ";
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");

        let (Json(plan),): (Json<Value>,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{explain}{}",
            super::super::get::SELECT_BY_REF
        )))
        .bind("Data")
        .bind("orders")
        .bind("1.0.0")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("by-ref read explains");
        assert_eq!(probed_indexes(&plan), ["cards_identity_unique"], "{plan}");
        assert_eq!(plan[0]["Plan"]["Actual Rows"], 1, "{plan}");
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{explain}{}",
            super::super::get::SELECT_BY_UID
        )))
        .bind(data)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("by-UID read explains");
        let indexes = probed_indexes(&plan);
        assert!(
            indexes == ["cards_pkey"] || indexes == ["cards_tenant_uid_unique"],
            "{plan}"
        );
        assert_eq!(plan[0]["Plan"]["Actual Rows"], 1, "{plan}");

        // The 1,121 edges of `orders` and the 10,000 of `events`.
        let orders = card_ref(CardKind::Data, "orders", "1.0.0");
        let events = card_ref(CardKind::Data, "events", "1.0.0");
        let mut reads = Vec::new();
        for (card, prefix, sources) in [
            (&orders, "verifier", &verifiers),
            (&events, "check", &checks),
        ] {
            let first = RelatedQuery {
                card,
                inbound: true,
                kinds: &[CardKind::Verifier],
                with_inbound: false,
                after: None,
                limit: 50,
                visible: None,
            };
            let continuation = RelatedQuery {
                after: Some((
                    "Verifier".to_owned(),
                    format!("{prefix}-0049"),
                    "1.0.0".to_owned(),
                    sources[49],
                )),
                ..first.clone()
            };
            for page in [first, continuation] {
                let (Json(plan),): (Json<Value>,) = related_statement(explain, &page)
                    .build_query_as()
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("Verifier page explains");
                let indexes = probed_indexes(&plan);
                assert!(indexes.contains(&"cards_identity_unique"), "{plan}");
                assert!(
                    !plan_nodes(&plan)
                        .iter()
                        .any(|node| node["Node Type"] == "Sort"
                            || node["Node Type"] == "Incremental Sort"),
                    "{plan}"
                );
                let edges: Vec<&Value> = plan_nodes(&plan)
                    .into_iter()
                    .filter(|node| node["Relation Name"] == "card_relationships")
                    .collect();
                assert_eq!(edges.len(), 1, "{plan}");
                assert_eq!(
                    edges[0]["Index Name"], "card_relationships_inbound_page",
                    "{plan}"
                );
                assert_eq!(plan[0]["Plan"]["Actual Rows"], 51, "{plan}");
                reads.push(edges[0]["Actual Rows"].clone());
            }
        }
        assert_eq!(
            reads,
            [51, 51, 51, 51].map(Value::from),
            "edges read per page"
        );
    }

    /// A Card read by reference resolves the live row at an identity: a
    /// failed row beside a live one is skipped, and an identity holding only
    /// an expired row reads as not found while that row stays readable by
    /// UID.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding fails, or a read
    /// returns another row or error.
    #[tokio::test]
    async fn card_read_by_reference_resolves_only_the_live_row() {
        use crate::queries::cards::{get_card_by_ref, get_card_by_uid};

        let fixture = PgFixture::start().await.expect("fixture starts");
        let spec = serde_json::json!({
            "provider": "openai",
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hello"}]
        });
        seed(&fixture, "Prompt", "twice", "1.0.0", "failed", spec.clone()).await;
        let live = seed(&fixture, "Prompt", "twice", "1.0.0", "active", spec.clone()).await;
        let expired = seed(&fixture, "Prompt", "lapsed", "1.0.0", "expired", spec).await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let read = |name: &str| {
            let identity = card_ref(CardKind::Prompt, name, "1.0.0");
            (identity.name, identity.version)
        };
        let (name, version) = read("twice");
        let row = get_card_by_ref(&mut conn, CardKind::Prompt, &name, &version)
            .await
            .expect("the live row resolves");
        assert_eq!(row.card_uid.as_uuid(), live);
        let (name, version) = read("lapsed");
        let missing = get_card_by_ref(&mut conn, CardKind::Prompt, &name, &version)
            .await
            .expect_err("an expired row is not the Card");
        assert_eq!(missing.code(), "WYRD_REGISTRY_404_CARD_NOT_FOUND");
        let row = get_card_by_uid(&mut conn, &CardUid::from_uuid(expired).expect("uid"))
            .await
            .expect("the expired row stays readable by UID");
        assert_eq!(row.card_uid.as_uuid(), expired);
    }

    /// Repository families, their selected policy, full name and bindings,
    /// and the reachable repositories no Card names arrive in one page
    /// statement and one count statement, filtered and paged in SQL; the
    /// count covers every row the filters keep, whatever the cursor.
    ///
    /// # Panics
    /// Panics when the fixture cannot start or a page returns other rows or
    /// statements.
    #[tokio::test]
    async fn repository_listing_pages_and_counts_the_filtered_rows() {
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
        for version in ["1.9.0", "1.10.0"] {
            seed(
                &fixture,
                "Repository",
                "lost",
                version,
                "active",
                serde_json::json!({ "repository_id": "9" }),
            )
            .await;
        }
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
        assert_eq!(
            statements.len(),
            2,
            "one page and one count: {statements:?}"
        );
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
                (Some("lost"), None, 2, None, Some("1.10.0"), 0, "unselected"),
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
        assert_eq!(statements.len(), 2, "{statements:?}");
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
            .expect("search");
        assert_eq!(named.total, 1, "the count covers only matching rows");
        assert_eq!(
            named
                .rows
                .iter()
                .map(|row| row.name.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("web")]
        );

        let inactive = RepositoryListQuery {
            readiness: Some(vec!["inactive", "none", "unselected"]),
            ..all.clone()
        };
        let shown = list_repositories(&mut conn, &inactive).await.expect("show");
        assert_eq!((shown.rows.len(), shown.total), (2, 2));

        let reachable = RepositoryListQuery {
            reachable: true,
            ..all.clone()
        };
        let reached = list_repositories(&mut conn, &reachable)
            .await
            .expect("reachable");
        assert_eq!((reached.rows.len(), reached.total), (3, 3));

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
    /// 500-version caps: each page is one page and one count statement, and
    /// every family keeps its selected version, full name and selected
    /// binding count.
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
            assert_eq!(statements.len(), 2, "{statements:?}");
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
