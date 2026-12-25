//! Composable, keyset-paginated collection query for `wyrd.cards`.
#![deny(missing_docs)]
// raw-query grep allowlist: list/lookup uses QueryBuilder for dynamic filters and
// column projection. Every statement runs on a TenantConn (RLS) and filters
// FORCE RLS scopes every statement; run `mise run sqlx:prepare` to promote
// static shapes to macros.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, Postgres, QueryBuilder};
use wyrd_semver::VersionRange;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::query::{MetadataQuery, QueryFieldErrorDetail};

use crate::queries::cards::field_resolver::CardFieldResolver;
use crate::queries::cards::registry_db_error;
use crate::queries::cards::version_sql::push_bounds;
use crate::query::compile_query;
use crate::row_types::cards::{
    CARD_ROW_COLUMNS, CARD_SUMMARY_COLUMNS, CardRow, CardStatus, CardSummaryRow,
};
use crate::tenant_conn::TenantConn;

/// Maximum page size for list queries.
pub const MAX_LIST_LIMIT: u32 = 200;

/// The order a [`query_cards`] page lists Card versions in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ListOrder {
    /// Oldest registration first, `(created_at, card_uid)` ascending.
    #[default]
    Registration,
    /// One family's versions, highest SemVer precedence first; versions of
    /// equal precedence, such as builds of one release, by Card UID
    /// descending. Requires the query's kind and name.
    VersionDesc,
}

/// The listed row a page continues after, in its order's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListPosition {
    /// A [`ListOrder::Registration`] position.
    Registration {
        /// The row's registration time.
        created_at: DateTime<Utc>,
        /// The row's Card UID.
        uid: CardUid,
    },
    /// A [`ListOrder::VersionDesc`] position.
    Version {
        /// The row's `version_precedence` bytes.
        precedence: Vec<u8>,
        /// The row's Card UID.
        uid: CardUid,
    },
}

/// Pagination cursor for card list queries.
#[derive(Debug, Clone)]
pub struct ListCursor {
    /// Continue after this row; `None` starts from the first.
    pub after: Option<ListPosition>,
    /// Page size (must be in `1..=MAX_LIST_LIMIT`).
    pub limit: u32,
}

/// One page of card rows.
#[derive(Debug, Clone)]
pub struct ListPage<T> {
    /// Rows in this page, in the query's order.
    pub items: Vec<T>,
    /// Cursor for the next page; `None` when exhausted.
    pub next: Option<ListCursor>,
}

/// Composable card collection query.
#[derive(Debug, Clone, Default)]
pub struct CardQuery {
    /// Restrict to one kind.
    pub kind: Option<CardKind>,
    /// Restrict to one card name.
    pub name: Option<CardName>,
    /// Restrict to versions within a range.
    pub version_range: Option<VersionRange>,
    /// Restrict to one lifecycle status. `None` excludes only deleted rows.
    pub status: Option<CardStatus>,
    /// Optional metadata filter over labels, annotations, and reserved columns.
    pub filter: Option<MetadataQuery>,
    /// Include pre-release versions. Default false excludes pre-releases.
    pub include_prerelease: bool,
    /// The Card families and exact versions the caller may read; `None`
    /// reads every Card, an empty list none.
    pub visible: Option<Vec<CardPermissionScope>>,
    /// The page order.
    pub order: ListOrder,
}

fn validate_cursor(cursor: &ListCursor) -> Result<(), WyrdError> {
    if cursor.limit == 0 || cursor.limit > MAX_LIST_LIMIT {
        return Err(WyrdError::registry_list_limit_out_of_range(
            cursor.limit,
            MAX_LIST_LIMIT,
        ));
    }
    Ok(())
}

/// Refuse an order the query cannot page: version order lists one family,
/// and a cursor continues only the order that produced it.
fn validate_order(query: &CardQuery, cursor: &ListCursor) -> Result<(), WyrdError> {
    if query.order == ListOrder::VersionDesc && (query.kind.is_none() || query.name.is_none()) {
        return Err(WyrdError::Validation {
            message: "order version_desc lists one Card family: name its kind and name".into(),
            details: serde_json::Value::Null,
        });
    }
    let matches = match (&cursor.after, query.order) {
        (None, _)
        | (Some(ListPosition::Registration { .. }), ListOrder::Registration)
        | (Some(ListPosition::Version { .. }), ListOrder::VersionDesc) => true,
        (Some(_), _) => false,
    };
    if !matches {
        return Err(WyrdError::registry_invalid_card_spec(
            "cursor continues a listing in another order",
        ));
    }
    Ok(())
}

/// Run a composable, keyset-paginated card query within the caller's tenant.
///
/// Reads one page of [`CardSummaryRow`]s, filters and readable scopes applied
/// before the `LIMIT`, in the query's [`ListOrder`]: registration order
/// across the tenant, or one family's versions highest SemVer precedence
/// first. One more row than `limit` is read to decide the next cursor,
/// which continues after the last row shown.
///
/// # Errors
/// Returns list-limit, query-field, invalid-version, or registry-unavailable
/// errors depending on validation and database execution;
/// `WYRD_SPEC_400_VALIDATION` for version order without a kind and name;
/// and `WYRD_REGISTRY_400_INVALID_CARD_SPEC` for a cursor of another order.
#[tracing::instrument(
    skip(conn, query),
    fields(
        tenant_id = %conn.data_tenant_id(),
        limit = cursor.limit,
        order = ?query.order,
        has_filter = query.filter.is_some(),
        has_kind = query.kind.is_some(),
        has_name = query.name.is_some(),
        has_version_range = query.version_range.is_some(),
        has_status = query.status.is_some(),
    )
)]
pub async fn query_cards(
    conn: &mut TenantConn<'_>,
    query: &CardQuery,
    cursor: ListCursor,
) -> Result<ListPage<CardSummaryRow>, WyrdError> {
    validate_cursor(&cursor)?;
    validate_order(query, &cursor)?;

    // The metadata filter can compile to a regex predicate (SIMILAR TO / ~).
    // Postgres rejects trivially-invalid patterns but can run slowly on
    // pathological inputs from callers. 5s caps any single list query and
    // matches the server-level per-request deadline.
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;

    let rows = list_statement("", query, &cursor)?
        .build_query_as::<ListedRow>()
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(map_query_db_error)?;

    Ok(build_page(rows, cursor, query.order))
}

/// A [`query_cards`] row: its summary and the version-order key a version
/// cursor continues from, which never leaves this module.
#[derive(FromRow)]
struct ListedRow {
    #[sqlx(flatten)]
    summary: CardSummaryRow,
    /// SemVer precedence as order-preserving bytes, generated by
    /// `wyrd.semver_precedence`; build metadata is not part of it.
    version_precedence: Vec<u8>,
}

/// The page statement of [`query_cards`], after `prefix` (empty, or an
/// `EXPLAIN` for plan tests).
fn list_statement(
    prefix: &str,
    query: &CardQuery,
    cursor: &ListCursor,
) -> Result<QueryBuilder<Postgres>, WyrdError> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
        "{prefix}SELECT {CARD_SUMMARY_COLUMNS}, version_precedence FROM wyrd.cards"
    ));
    qb.push(" WHERE TRUE");
    push_card_filters(&mut qb, query)?;
    match &cursor.after {
        Some(ListPosition::Registration { created_at, uid }) => {
            qb.push(" AND (created_at, card_uid) > (")
                .push_bind(*created_at)
                .push(", ")
                .push_bind(uid.as_uuid())
                .push(")");
        }
        Some(ListPosition::Version { precedence, uid }) => {
            qb.push(" AND (version_precedence, card_uid) < (")
                .push_bind(precedence.clone())
                .push(", ")
                .push_bind(uid.as_uuid())
                .push(")");
        }
        None => {}
    }
    qb.push(match query.order {
        ListOrder::Registration => " ORDER BY created_at ASC, card_uid ASC LIMIT ",
        ListOrder::VersionDesc => " ORDER BY version_precedence DESC, card_uid DESC LIMIT ",
    });
    qb.push_bind(i64::from(cursor.limit) + 1);
    Ok(qb)
}

/// The readable Card inventory of a tenant: version counts per kind and the
/// newest registrations.
#[derive(Debug, Clone)]
pub struct CardInventory {
    /// Non-deleted versions per stored kind name, prereleases included, in
    /// inventory display order: Verifier, Service, Agent, Prompt, Model and
    /// Data, then any other kind by name. A kind with no readable version is
    /// absent.
    pub counts: Vec<(String, i64)>,
    /// The `recent` most recently registered readable versions, newest first.
    pub recent: Vec<CardSummaryRow>,
}

/// Count the readable versions per kind and read the `recent` newest ones,
/// with the same lifecycle and visibility predicates the inventory list
/// uses: deleted rows are absent, prereleases present, and `visible` limits
/// a scoped reader to its granted families and exact versions.
///
/// # Errors
/// Returns list-limit errors when `recent` is zero or above
/// [`MAX_LIST_LIMIT`], and `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` on
/// database errors.
#[tracing::instrument(skip(conn, visible), fields(tenant_id = %conn.data_tenant_id(), recent, scoped = visible.is_some()))]
pub async fn card_inventory(
    conn: &mut TenantConn<'_>,
    visible: Option<Vec<CardPermissionScope>>,
    recent: u32,
) -> Result<CardInventory, WyrdError> {
    validate_cursor(&ListCursor {
        after: None,
        limit: recent,
    })?;
    let query = CardQuery {
        include_prerelease: true,
        visible,
        ..CardQuery::default()
    };
    let mut counted: QueryBuilder<Postgres> =
        QueryBuilder::new("SELECT kind, count(*) FROM wyrd.cards WHERE TRUE");
    push_card_filters(&mut counted, &query)?;
    counted.push(
        " GROUP BY kind ORDER BY array_position(\
         ARRAY['Verifier', 'Service', 'Agent', 'Prompt', 'Model', 'Data']::text[], kind) \
         NULLS LAST, kind",
    );
    let counts = counted
        .build_query_as::<(String, i64)>()
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;
    let mut newest: QueryBuilder<Postgres> = QueryBuilder::new(format!(
        "SELECT {CARD_SUMMARY_COLUMNS} FROM wyrd.cards WHERE TRUE"
    ));
    push_card_filters(&mut newest, &query)?;
    newest.push(" ORDER BY created_at DESC, card_uid DESC LIMIT ");
    newest.push_bind(i64::from(recent));
    let recent = newest
        .build_query_as::<CardSummaryRow>()
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)?;
    Ok(CardInventory { counts, recent })
}

/// Find an active card in a line whose spec hash matches.
///
/// Used during auto/scope registration to detect content-identical re-submits
/// before deciding whether to insert a new version row. Only non-deleted rows
/// are considered; the most recently registered version in the line is
/// returned when multiple rows share the same hash.
///
/// # Errors
/// Returns `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` on database errors.
pub async fn find_card_by_spec_hash(
    conn: &mut TenantConn<'_>,
    kind: CardKind,
    name: &CardName,
    spec_hash: &str,
) -> Result<Option<CardRow>, WyrdError> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
        "SELECT {CARD_ROW_COLUMNS} FROM wyrd.cards \
         WHERE status <> 'deleted' AND kind = "
    ));
    qb.push_bind(kind.wire_name());
    qb.push(" AND name = ").push_bind(name.as_str());
    qb.push(" AND spec_hash = ").push_bind(spec_hash);
    qb.push(" ORDER BY version_major DESC, version_minor DESC, version_patch DESC LIMIT 1");

    qb.build_query_as::<CardRow>()
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(registry_db_error)
}

/// True when a card with this uid exists in the tenant, including deleted rows.
///
/// # Errors
/// Returns `WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE` on database errors.
pub async fn check_uid_exists(conn: &mut TenantConn<'_>, uid: &CardUid) -> Result<bool, WyrdError> {
    let found: Option<(i32,)> =
        sqlx::query_as("SELECT 1 FROM wyrd.cards WHERE card_uid = $1 LIMIT 1")
            .bind(uid.as_uuid())
            .fetch_optional(&mut **conn.transaction())
            .await
            .map_err(registry_db_error)?;
    Ok(found.is_some())
}

/// Append all `CardQuery` WHERE predicates to `qb`.
///
/// Filters are flat: status (non-deleted by default), `kind`, `name`,
/// prerelease exclusion, version range, and the metadata query. Does not
/// touch ORDER BY, LIMIT, or the keyset cursor — those are the caller's
/// responsibility.
///
/// # Errors
/// Returns `WYRD_REGISTRY_400_INVALID_VERSION_BLOCK` when a version range
/// cannot be converted to SQL bounds, and the bound-push and metadata-query
/// compile errors of an unusable range or filter field.
fn push_card_filters(qb: &mut QueryBuilder<Postgres>, query: &CardQuery) -> Result<(), WyrdError> {
    match &query.status {
        Some(status) => {
            qb.push(" AND status = ").push_bind(status.as_db_str());
        }
        None => {
            qb.push(" AND status <> 'deleted'");
        }
    }
    if let Some(kind) = &query.kind {
        qb.push(" AND kind = ").push_bind(kind.wire_name());
    }
    if let Some(name) = &query.name {
        qb.push(" AND name = ").push_bind(name.as_str());
    }
    if !query.include_prerelease {
        qb.push(" AND NOT version_is_prerelease");
    }
    if let Some(range) = &query.version_range {
        let bounds = range
            .to_bounds()
            .map_err(|e| WyrdError::registry_invalid_version_block(e.to_string()))?;
        push_bounds(qb, &bounds)?;
    }
    if let Some(filter) = &query.filter {
        qb.push(" AND ");
        compile_query(filter, &CardFieldResolver, qb)?;
    }
    if let Some(visible) = &query.visible {
        push_visible(qb, visible);
    }
    Ok(())
}

/// Append the predicate keeping only rows in `visible`: a family scope
/// matches every version of its kind and name, an exact scope only its UID.
/// An empty list matches nothing.
pub(crate) fn push_visible(qb: &mut QueryBuilder<Postgres>, visible: &[CardPermissionScope]) {
    push_visible_as(qb, "", visible);
}

/// [`push_visible`] over the Card columns of `alias`, written `alias.` (or
/// empty for unqualified columns), for a statement joining several Cards.
pub(crate) fn push_visible_as(
    qb: &mut QueryBuilder<Postgres>,
    alias: &str,
    visible: &[CardPermissionScope],
) {
    qb.push(" AND (FALSE");
    for scope in visible {
        qb.push(format!(" OR ({alias}kind = "))
            .push_bind(scope.kind().wire_name())
            .push(format!(" AND {alias}name = "))
            .push_bind(scope.name().as_str().to_owned());
        if let CardPermissionScope::Version { uid, .. } = scope {
            qb.push(format!(" AND {alias}card_uid = "))
                .push_bind(uid.as_uuid());
        }
        qb.push(")");
    }
    qb.push(")");
}

fn map_query_db_error(e: sqlx::Error) -> WyrdError {
    if let Some(db) = e.as_database_error()
        && db.code().as_deref() == Some("2201B")
    {
        return WyrdError::query_invalid_field_detail(
            "regex rejected by the query engine",
            QueryFieldErrorDetail {
                reason: "regex_rejected",
                surface: Some("cards"),
                ..Default::default()
            },
        );
    }
    registry_db_error(e)
}

/// Keep the first `limit` rows and, when the probe row shows more, continue
/// after the last row kept.
fn build_page(
    mut rows: Vec<ListedRow>,
    cursor: ListCursor,
    order: ListOrder,
) -> ListPage<CardSummaryRow> {
    let has_more = rows.len() > cursor.limit as usize;
    rows.truncate(cursor.limit as usize);
    let next = rows.last().filter(|_| has_more).map(|last| {
        let uid = CardUid::from_uuid(last.summary.card_uid)
            .expect("card_uid from DB always parses as UUIDv7");
        let after = match order {
            ListOrder::Registration => ListPosition::Registration {
                created_at: last.summary.created_at,
                uid,
            },
            ListOrder::VersionDesc => ListPosition::Version {
                precedence: last.version_precedence.clone(),
                uid,
            },
        };
        ListCursor {
            after: Some(after),
            limit: cursor.limit,
        }
    });
    ListPage {
        items: rows.into_iter().map(|row| row.summary).collect(),
        next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_cursor_rejects_zero_limit() {
        let cursor = ListCursor {
            after: None,
            limit: 0,
        };
        let err = validate_cursor(&cursor).expect_err("limit 0 must be rejected");
        assert_eq!(err.code(), "WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE");
    }

    #[test]
    fn validate_cursor_rejects_overlimit() {
        let cursor = ListCursor {
            after: None,
            limit: MAX_LIST_LIMIT + 1,
        };
        let err = validate_cursor(&cursor).expect_err("limit > MAX must be rejected");
        assert_eq!(err.code(), "WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE");
    }

    #[test]
    fn validate_cursor_accepts_boundary_values() {
        for limit in [1, MAX_LIST_LIMIT] {
            let cursor = ListCursor { after: None, limit };
            validate_cursor(&cursor).expect("boundary limit must be accepted");
        }
    }
}

#[cfg(test)]
mod pg_tests {
    use std::cmp::Ordering;

    use serde_json::{Value, json};
    use sqlx::types::Json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::{PgFixture, plan_nodes};
    use wyrd_semver::VersionBlock;
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::{CardName, CardUid};

    use super::{CardQuery, ListCursor, ListOrder, ListPage, list_statement, query_cards};
    use crate::queries::cards::lookup::pg_tests::{capture, seed, superuser};
    use crate::row_types::cards::CardSummaryRow;
    use crate::tenant_conn::TenantConn;

    /// Versions whose SemVer precedence a byte-wise or numeric-column order
    /// gets wrong: numeric against text prerelease identifiers, identifier
    /// prefixes, multi-digit numbers and builds of one release.
    const TRICKY: [&str; 17] = [
        "1.0.0-2",
        "1.0.0-10",
        "1.0.0-a-b",
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
        "1.0.0+b1",
        "1.0.0+b2",
        "1.2.0",
        "1.10.0",
        "2.0.0",
        "10.0.0",
    ];

    fn family(name: &str) -> CardName {
        CardName::new(name).expect("name")
    }

    /// The version page query of one Service family, prereleases included.
    fn versions_of(name: &str) -> CardQuery {
        CardQuery {
            kind: Some(CardKind::Service),
            name: Some(family(name)),
            include_prerelease: true,
            order: ListOrder::VersionDesc,
            ..CardQuery::default()
        }
    }

    /// Every page of `query`, 50 rows each, with the statements each page
    /// ran.
    ///
    /// # Panics
    /// Panics when a page fails.
    async fn every_page(
        conn: &mut TenantConn<'_>,
        query: &CardQuery,
    ) -> Vec<(Vec<CardSummaryRow>, Vec<String>)> {
        let mut pages = Vec::new();
        let mut cursor = ListCursor {
            after: None,
            limit: 50,
        };
        loop {
            let (page, statements) = capture(query_cards(conn, query, cursor)).await;
            let ListPage { items, next } = page.expect("page reads");
            pages.push((items, statements));
            match next {
                Some(next) => cursor = next,
                None => return pages,
            }
        }
    }

    /// The reference order: SemVer precedence descending from the existing
    /// SemVer owner, then Card UID descending for equal precedence.
    fn reference_order(rows: &mut [(String, Uuid)]) {
        rows.sort_by(|left, right| {
            let precedence = |version: &str| {
                VersionBlock::parse(version)
                    .and_then(|block| block.semver())
                    .expect("stored versions parse")
            };
            match precedence(&right.0).cmp_precedence(&precedence(&left.0)) {
                Ordering::Equal => right.1.cmp(&left.1),
                unequal => unequal,
            }
        });
    }

    /// A family of 537 readable versions, past the old 500-version cap,
    /// pages highest SemVer precedence first in 50-row pages: the order
    /// equals the SemVer owner's precedence with Card UID breaking build
    /// ties, each page is the timeout setting plus one SELECT whatever its
    /// size, and continuation starts after the last row shown.
    ///
    /// # Panics
    /// Panics when seeding fails or a page returns other rows or statements.
    #[tokio::test]
    async fn version_pages_follow_semver_precedence_past_five_hundred_versions() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        // Card UIDs are UUIDv7: an md5 with the version and variant nibbles
        // overlaid stands in on PostgreSQL 16, which has no `uuidv7()`.
        superuser(
            &fixture,
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                                     status, sub_principal_id, act_principal_id)
             SELECT overlay(overlay(md5('web' || g) placing '7' from 13) placing '8' from 17)::uuid,
                    $1, 'Service', 'web', '0.' || (g / 10) || '.' || (g % 10),
                    '{}', 'h', 'active', gen_random_uuid(), gen_random_uuid()
               FROM generate_series(1, 520) AS g",
        )
        .await;
        for version in TRICKY {
            seed(&fixture, "Service", "web", version, "active", json!({})).await;
        }
        seed(&fixture, "Service", "one", "1.0.0", "active", json!({})).await;
        seed(&fixture, "Service", "other", "99.0.0", "active", json!({})).await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");

        let pages = every_page(&mut conn, &versions_of("web")).await;
        let sizes: Vec<usize> = pages.iter().map(|(rows, _)| rows.len()).collect();
        assert_eq!(sizes, [vec![50; 10], vec![37]].concat());
        for (_, statements) in &pages {
            assert_eq!(statements.len(), 2, "timeout and one page: {statements:?}");
        }
        let listed: Vec<(String, Uuid)> = pages
            .into_iter()
            .flat_map(|(rows, _)| rows)
            .map(|row| (row.version, row.card_uid))
            .collect();
        let mut expected = listed.clone();
        reference_order(&mut expected);
        assert_eq!(listed, expected);
        let tricky: Vec<&str> = listed
            .iter()
            .map(|(version, _)| version.as_str())
            .filter(|version| TRICKY.contains(version))
            .collect();
        assert_eq!(&tricky[..4], ["10.0.0", "2.0.0", "1.10.0", "1.2.0"]);
        let mut builds = tricky[4..7].to_vec();
        builds.sort_unstable();
        assert_eq!(builds, ["1.0.0", "1.0.0+b1", "1.0.0+b2"], "builds tie");
        assert_eq!(
            &tricky[7..],
            [
                "1.0.0-rc.1",
                "1.0.0-beta.11",
                "1.0.0-beta.2",
                "1.0.0-beta",
                "1.0.0-alpha.beta",
                "1.0.0-alpha.1",
                "1.0.0-alpha",
                "1.0.0-a-b",
                "1.0.0-10",
                "1.0.0-2",
            ]
        );

        let (one, statements) = capture(query_cards(
            &mut conn,
            &versions_of("one"),
            ListCursor {
                after: None,
                limit: 50,
            },
        ))
        .await;
        assert_eq!(one.expect("one version").items.len(), 1);
        assert_eq!(
            statements.len(),
            2,
            "a 1-row page costs a 50-row page's statements"
        );
    }

    /// A reader granted three exact versions sees only those, in precedence
    /// order, across a page boundary: the denied versions between them are
    /// filtered before the `LIMIT` and never shift or end a page.
    ///
    /// # Panics
    /// Panics when seeding fails or a page returns other rows.
    #[tokio::test]
    async fn version_pages_skip_denied_neighbouring_versions() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let mut granted = Vec::new();
        for (index, version) in ["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"]
            .into_iter()
            .enumerate()
        {
            let uid = seed(&fixture, "Service", "web", version, "active", json!({})).await;
            if index % 2 == 0 {
                granted.push(CardPermissionScope::version(
                    CardKind::Service,
                    family("web"),
                    CardUid::from_uuid(uid).expect("uid"),
                ));
            }
        }
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let query = CardQuery {
            visible: Some(granted),
            ..versions_of("web")
        };
        let first = query_cards(
            &mut conn,
            &query,
            ListCursor {
                after: None,
                limit: 2,
            },
        )
        .await
        .expect("first page");
        let second = query_cards(&mut conn, &query, first.next.clone().expect("a next page"))
            .await
            .expect("second page");
        let versions = |page: &ListPage<CardSummaryRow>| -> Vec<String> {
            page.items.iter().map(|row| row.version.clone()).collect()
        };
        assert_eq!(versions(&first), ["1.4.0", "1.2.0"]);
        assert_eq!(versions(&second), ["1.0.0"]);
        assert!(second.next.is_none());
    }

    /// Version order lists one family, a cursor continues only its own
    /// order, and the default order stays registration order with its own
    /// cursor.
    ///
    /// # Panics
    /// Panics when seeding fails or a listing answers otherwise.
    #[tokio::test]
    async fn orders_refuse_foreign_cursors_and_unnamed_families() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        for version in ["2.0.0", "1.0.0", "3.0.0"] {
            seed(&fixture, "Service", "web", version, "active", json!({})).await;
        }
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let one = ListCursor {
            after: None,
            limit: 1,
        };
        let unnamed = CardQuery {
            name: None,
            ..versions_of("web")
        };
        let refused = query_cards(&mut conn, &unnamed, one.clone())
            .await
            .expect_err("version order needs a family");
        assert_eq!(refused.code(), "WYRD_SPEC_400_VALIDATION");

        let registration = CardQuery {
            order: ListOrder::Registration,
            ..versions_of("web")
        };
        let first = query_cards(&mut conn, &registration, one.clone())
            .await
            .expect("registration page");
        assert_eq!(first.items[0].version, "2.0.0", "oldest registration first");
        let registration_next = first.next.expect("registration continues");
        let second = query_cards(&mut conn, &registration, registration_next.clone())
            .await
            .expect("registration continues");
        assert_eq!(second.items[0].version, "1.0.0");
        let foreign = query_cards(&mut conn, &versions_of("web"), registration_next)
            .await
            .expect_err("a registration cursor cannot continue version order");
        assert_eq!(foreign.code(), "WYRD_REGISTRY_400_INVALID_CARD_SPEC");

        let version_next = query_cards(&mut conn, &versions_of("web"), one)
            .await
            .expect("version page")
            .next
            .expect("version continues");
        let foreign = query_cards(&mut conn, &registration, version_next)
            .await
            .expect_err("a version cursor cannot continue registration order");
        assert_eq!(foreign.code(), "WYRD_REGISTRY_400_INVALID_CARD_SPEC");
    }

    /// A page carries the summary projection: a Service's string
    /// description, and no description for a non-string one or another
    /// kind's.
    ///
    /// # Panics
    /// Panics when seeding fails or a row projects otherwise.
    #[tokio::test]
    async fn pages_project_the_service_description_only() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        seed(
            &fixture,
            "Service",
            "web",
            "1.0.0",
            "active",
            json!({ "description": "Web" }),
        )
        .await;
        seed(
            &fixture,
            "Service",
            "web",
            "2.0.0",
            "active",
            json!({ "description": 7 }),
        )
        .await;
        seed(
            &fixture,
            "Model",
            "web",
            "1.0.0",
            "active",
            json!({ "description": "Model" }),
        )
        .await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let page = query_cards(
            &mut conn,
            &CardQuery {
                name: Some(family("web")),
                ..CardQuery::default()
            },
            ListCursor {
                after: None,
                limit: 50,
            },
        )
        .await
        .expect("page reads");
        let described: Vec<(&str, &str, Option<&str>)> = page
            .items
            .iter()
            .map(|row| {
                (
                    row.kind.as_str(),
                    row.version.as_str(),
                    row.description.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            described,
            [
                ("Service", "1.0.0", Some("Web")),
                ("Service", "2.0.0", None),
                ("Model", "1.0.0", None),
            ]
        );
    }

    /// The `EXPLAIN` plan of one list page.
    ///
    /// # Panics
    /// Panics when the statement does not explain.
    async fn explain(conn: &mut TenantConn<'_>, query: &CardQuery, cursor: &ListCursor) -> Value {
        let (Json(plan),): (Json<Value>,) = list_statement("EXPLAIN (FORMAT JSON) ", query, cursor)
            .expect("statement builds")
            .build_query_as()
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("page explains");
        plan
    }

    /// The indexes `plan` reads, after asserting it neither scans
    /// `wyrd.cards` sequentially nor sorts.
    ///
    /// # Panics
    /// Panics when the plan scans the table or sorts.
    fn ordered_indexes(plan: &Value) -> Vec<String> {
        let nodes = plan_nodes(plan);
        assert!(
            !nodes.iter().any(|node| node["Node Type"] == "Seq Scan"
                || node["Node Type"] == "Sort"
                || node["Node Type"] == "Incremental Sort"),
            "{plan}"
        );
        nodes
            .iter()
            .filter_map(|node| node["Index Name"].as_str().map(str::to_owned))
            .collect()
    }

    /// Over a tenant of 20,000 analyzed Cards, the first and a continued
    /// version page are one ordered range of `cards_family_version_page`,
    /// and registration pages across kinds and for one kind read
    /// `cards_registration_page` and `cards_kind_registration_page`, with no
    /// sort and no sequential scan.
    ///
    /// # Panics
    /// Panics when seeding or `EXPLAIN` fails, or a plan sorts, scans or
    /// misses its index.
    #[tokio::test]
    async fn list_pages_read_their_order_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        superuser(
            &fixture,
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                                     status, sub_principal_id, act_principal_id, created_at)
             SELECT overlay(overlay(md5(g::text) placing '7' from 13) placing '8' from 17)::uuid,
                    $1, (ARRAY['Service', 'Model', 'Data', 'Prompt'])[1 + g % 4],
                    'family-' || (g % 200), (g / 200) || '.' || (g % 7) || '.0-rc.' || g,
                    '{}', 'h', 'active', gen_random_uuid(), gen_random_uuid(),
                    now() - g * interval '1 second'
               FROM generate_series(1, 20000) AS g",
        )
        .await;
        superuser(&fixture, "ANALYZE wyrd.cards").await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let first = ListCursor {
            after: None,
            limit: 50,
        };
        let family = CardQuery {
            kind: Some(CardKind::Service),
            ..versions_of("family-4")
        };
        let page = query_cards(&mut conn, &family, first.clone())
            .await
            .expect("family page");
        let continued = page.next.expect("the family has more than 50 versions");
        for cursor in [&first, &continued] {
            let plan = explain(&mut conn, &family, cursor).await;
            assert_eq!(
                ordered_indexes(&plan),
                ["cards_family_version_page"],
                "{plan}"
            );
        }
        let everything = CardQuery {
            include_prerelease: true,
            ..CardQuery::default()
        };
        let plan = explain(&mut conn, &everything, &first).await;
        assert_eq!(
            ordered_indexes(&plan),
            ["cards_registration_page"],
            "{plan}"
        );
        let one_kind = CardQuery {
            kind: Some(CardKind::Model),
            ..everything
        };
        let plan = explain(&mut conn, &one_kind, &first).await;
        assert_eq!(
            ordered_indexes(&plan),
            ["cards_kind_registration_page"],
            "{plan}"
        );
    }
}
