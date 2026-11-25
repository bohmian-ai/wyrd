mod pg_tests {
    //! Durable proof that finding feedback keeps one revisioned row per
    //! author and finding, refuses stale changes, pages other authors in
    //! save order, and stays inside its tenant.

    use serde_json::json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_sql::queries::verification_feedback::{
        FeedbackTarget, FeedbackValue, author_feedback, insert_feedback, other_feedback,
        update_feedback,
    };

    /// A save of `assessment` by a user with no delegation.
    fn value(assessment: &'static str) -> FeedbackValue<'static> {
        static EMPTY: std::sync::LazyLock<serde_json::Value> =
            std::sync::LazyLock::new(|| json!([]));
        FeedbackValue {
            assessment,
            note: None,
            author_kind: "user",
            delegation: &EMPTY,
        }
    }

    /// A first save is recorded once at revision 1; a racing first save
    /// records nothing; a change at the current revision advances it and a
    /// stale one changes nothing; other authors page in save order without
    /// the reader; another tenant sees none of it.
    ///
    /// # Panics
    /// Panics when a row, revision, page, or tenant boundary differs from
    /// the one expected.
    #[tokio::test]
    async fn feedback_rows_are_per_author_revisioned_and_tenant_bound() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let target = FeedbackTarget {
            execution_id: Uuid::now_v7(),
            result_id: Uuid::now_v7(),
            report_step: "review",
            report_item: None,
            finding_id: "F-1",
        };
        let (me, ann, bo) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut conn = fixture.tenant_conn().await.expect("conn opens");
        let first = insert_feedback(&mut conn, target, me, value("correct"))
            .await
            .expect("insert runs")
            .expect("first save records");
        assert_eq!((first.revision, first.assessment.as_str()), (1, "correct"));
        assert!(
            insert_feedback(&mut conn, target, me, value("incorrect"))
                .await
                .expect("insert runs")
                .is_none()
        );
        let changed = update_feedback(&mut conn, target, me, 1, value("not_actionable"))
            .await
            .expect("update runs")
            .expect("current revision changes");
        assert_eq!(changed.revision, 2);
        assert!(
            update_feedback(&mut conn, target, me, 1, value("incorrect"))
                .await
                .expect("update runs")
                .is_none()
        );
        let other_item = FeedbackTarget {
            report_item: Some(0),
            ..target
        };
        assert!(
            author_feedback(&mut conn, other_item, me)
                .await
                .expect("read runs")
                .is_none()
        );
        for author in [ann, bo] {
            insert_feedback(&mut conn, target, author, value("incorrect"))
                .await
                .expect("insert runs")
                .expect("other author records");
        }
        conn.commit().await.expect("saves commit");

        let mut conn = fixture.tenant_conn().await.expect("conn opens");
        let mine = author_feedback(&mut conn, target, me)
            .await
            .expect("read runs")
            .expect("mine is stored");
        assert_eq!(
            (mine.revision, mine.assessment.as_str()),
            (2, "not_actionable")
        );
        let page = other_feedback(&mut conn, target, me, 0, 1)
            .await
            .expect("page runs");
        assert_eq!(
            page.iter().map(|row| row.author_id).collect::<Vec<_>>(),
            [ann]
        );
        let rest = other_feedback(&mut conn, target, me, page[0].id, 10)
            .await
            .expect("page runs");
        assert_eq!(
            rest.iter().map(|row| row.author_id).collect::<Vec<_>>(),
            [bo]
        );
        conn.commit().await.expect("reads commit");

        let tenant_b = fixture
            .seed_additional_tenant(&format!("feedback-{}", Uuid::now_v7()))
            .await
            .expect("second tenant seeds");
        let mut conn = fixture.tenant_conn_for(tenant_b).await.expect("B opens");
        assert!(
            author_feedback(&mut conn, target, me)
                .await
                .expect("read runs")
                .is_none()
        );
        assert!(
            other_feedback(&mut conn, target, Uuid::now_v7(), 0, 10)
                .await
                .expect("page runs")
                .is_empty()
        );
        conn.commit().await.expect("B commits");
    }
}
