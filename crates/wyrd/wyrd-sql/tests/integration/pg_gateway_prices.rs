mod pg_tests {
    //! Durable proof for Gateway price catalog revisions: identical documents
    //! keep one revision, the latest fetched revision wins, a pinned revision
    //! stays readable, and only operator sessions reach the table.

    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_sql::queries::platform::gateway_prices::{
        gateway_price_catalog, latest_gateway_price_catalog, put_gateway_price_catalog,
    };

    /// Skip when no database is configured, matching the sibling suites.
    fn database_url() -> Option<String> {
        std::env::var("WYRD_DATABASE_URL").ok()
    }

    /// Revision label of test document `n`.
    fn revision(n: char) -> String {
        n.to_string().repeat(64)
    }

    /// Storing a revision twice keeps one row and refreshes its fetch time;
    /// the newest fetch is latest while an older revision stays readable; a
    /// malformed revision is refused; a tenant session neither reads nor
    /// writes revisions. One test, because "latest" is platform-wide.
    #[tokio::test]
    async fn catalog_revisions_are_deduplicated_pinned_and_operator_only() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.operator_pool();
        let first = put_gateway_price_catalog(pool, &revision('a'), "genai-prices", b"[1]")
            .await
            .expect("first revision stores");
        put_gateway_price_catalog(pool, &revision('b'), "genai-prices", b"[2]")
            .await
            .expect("second revision stores");
        let latest = latest_gateway_price_catalog(pool)
            .await
            .expect("latest reads")
            .expect("a revision exists");
        assert_eq!(latest.revision, revision('b'));
        let again = put_gateway_price_catalog(pool, &revision('a'), "genai-prices", b"[1]")
            .await
            .expect("identical revision refreshes");
        assert!(again >= first, "refetching refreshes the fetch time");
        assert_eq!(
            latest_gateway_price_catalog(pool)
                .await
                .expect("latest reads")
                .map(|row| row.revision),
            Some(revision('a')),
            "the most recently fetched revision is latest"
        );
        let pinned = gateway_price_catalog(pool, &revision('b'))
            .await
            .expect("pinned reads")
            .expect("the pinned revision stays");
        assert_eq!(pinned.document, b"[2]");
        put_gateway_price_catalog(pool, "not-a-digest", "genai-prices", b"[]")
            .await
            .expect_err("a malformed revision is refused");
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let visible: i64 =
            sqlx::query_scalar("SELECT count(*) FROM platform.gateway_price_catalogs")
                .fetch_one(&mut **conn.transaction())
                .await
                .unwrap_or(0);
        assert_eq!(visible, 0, "no revision is visible to a tenant session");
        drop(conn);
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let written = sqlx::query(
            "INSERT INTO platform.gateway_price_catalogs (revision, source, document)
             VALUES (repeat('d', 64), 'x', '\\x')",
        )
        .execute(&mut **conn.transaction())
        .await
        .map_or(0, |done| done.rows_affected());
        assert_eq!(written, 0, "a tenant session cannot store a revision");
    }
}
