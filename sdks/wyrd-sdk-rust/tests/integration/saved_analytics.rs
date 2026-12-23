//! An engineer saves a query, a chart pinning it and a dashboard placing the
//! chart through `Analytics`, shares the dashboard with a teammate, and each
//! of them runs it with their own data authority.

use std::collections::BTreeMap;

use secrecy::ExposeSecret as _;
use wyrd_ai::WyrdError;
use wyrd_ai::analytics::{
    AccessLevel, Analytics, AnalyticsDefinition, AssetPageQuery, AssetRevisionRef, BindingSubject,
    ChartDefinition, ChartQuery, CreateAnalyticsAssetRequest, DashboardDefinition, DashboardPanel,
    ExecuteAnalyticsRequest, ExecuteDashboardDefinitionRequest, ExecuteDashboardRequest,
    ExecutionOutcome, ExecutionSelections, ExecutionTarget, GrantAssetAccessRequest,
    ListAnalyticsAssetsQuery, PanelChart, PanelLayout, ParameterBinding, PrincipalKindTag,
    QueryDefinition, QueryParam, RangeSpec, ScalarType, UpdateAnalyticsAssetRequest, VariableName,
    Visualization,
};

use crate::support::Deployment;

/// One aggregate read of a built-in table returning columns `t` and `n`.
const SQL: &str =
    "SELECT max(wyrd_ingested_at) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.drift.observations";

/// A query binding `$1` to the integer variable `n`, defaulting to 7.
///
/// # Panics
/// Panics when the fixed variable name is invalid.
fn query(sql: &str) -> AnalyticsDefinition {
    AnalyticsDefinition::Query(QueryDefinition {
        sql: sql.to_owned(),
        parameters: vec![ParameterBinding::Variable {
            name: VariableName::new("n").expect("variable name"),
            value_type: ScalarType::Integer,
            default: Some(QueryParam::Int(7)),
        }],
    })
}

/// Save `definition` under `title`.
fn create(title: &str, definition: AnalyticsDefinition) -> CreateAnalyticsAssetRequest {
    CreateAnalyticsAssetRequest {
        title: title.to_owned(),
        description: None,
        definition,
        association: None,
        provenance: None,
        place_on_family_dashboard: false,
    }
}

/// The author saves, revises and shares; the teammate reads and runs but
/// cannot edit; a stale save and a private dependency are refused with
/// their stable codes.
///
/// # Panics
/// Panics when a call fails or answers differently.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn engineer_saves_shares_and_runs_a_dashboard() {
    let deployment = Deployment::start().await;
    let author = Analytics::connect_with(
        &deployment.client(&deployment.key("sa-author", &["editor"]).await),
    )
    .await
    .expect("author connects");
    let teammate_account = deployment
        .server()
        .bootstrap_service("sa-teammate", &["viewer"])
        .await
        .expect("teammate bootstraps");
    let teammate_id = teammate_account.id();
    let teammate_key = teammate_account
        .api_key()
        .expect("teammate has an API key")
        .expose_secret()
        .to_owned();
    let teammate = Analytics::connect_with(&deployment.client(&teammate_key))
        .await
        .expect("teammate connects");

    let saved = author
        .create(&create("requests", query(SQL)))
        .await
        .expect("query saves");
    let pinned = AssetRevisionRef {
        id: saved.summary.id,
        revision: saved.revision,
    };
    let chart = author
        .create(&create(
            "requests chart",
            AnalyticsDefinition::Chart(ChartDefinition {
                visualization: Visualization::Timeseries {
                    x: "t".to_owned(),
                    y: vec!["n".to_owned()],
                    series: None,
                    mark: None,
                },
                unit: Some("requests".to_owned()),
                query: ChartQuery::Saved(pinned),
            }),
        ))
        .await
        .expect("chart saves");
    let board = author
        .create(&create(
            "overview",
            AnalyticsDefinition::Dashboard(DashboardDefinition {
                default_range: RangeSpec::Relative {
                    last: "6h".to_owned(),
                },
                variables: Vec::new(),
                panels: vec![DashboardPanel {
                    id: "requests".to_owned(),
                    title: None,
                    layout: PanelLayout {
                        x: 0,
                        y: 0,
                        w: 6,
                        h: 4,
                    },
                    chart: PanelChart::Saved(AssetRevisionRef {
                        id: chart.summary.id,
                        revision: 1,
                    }),
                }],
            }),
        ))
        .await
        .expect("dashboard saves");

    let revised = author
        .update(
            &saved.summary.id,
            &UpdateAnalyticsAssetRequest {
                base_revision: 1,
                title: "requests v2".to_owned(),
                description: None,
                definition: query(&format!("{SQL} + 1")),
            },
        )
        .await
        .expect("query revises");
    assert_eq!(revised.revision, 2);
    let stale = author
        .update(
            &saved.summary.id,
            &UpdateAnalyticsAssetRequest {
                base_revision: 1,
                title: "lost".to_owned(),
                description: None,
                definition: query(SQL),
            },
        )
        .await
        .expect_err("a stale base is refused");
    assert_eq!(stale.problem().code, "WYRD_ANALYTICS_409_REVISION_CONFLICT");
    let first = author
        .revision(&saved.summary.id, 1)
        .await
        .expect("revision 1 reads");
    assert_eq!(first.title, "requests");
    let listed = author
        .list(&ListAnalyticsAssetsQuery::default())
        .await
        .expect("assets list");
    assert_eq!(listed.assets.len(), 3);

    let run = author
        .execute(&ExecuteAnalyticsRequest {
            target: ExecutionTarget::Asset(AssetRevisionRef {
                id: chart.summary.id,
                revision: 1,
            }),
            selections: ExecutionSelections::default(),
            family: false,
        })
        .await
        .expect("chart runs");
    assert!(
        matches!(run.outcome, ExecutionOutcome::Populated { .. }),
        "{:?}",
        run.outcome
    );

    let hidden: WyrdError = teammate
        .get(&board.summary.id)
        .await
        .expect_err("an unshared dashboard is not visible");
    assert_eq!(hidden.problem().code, "WYRD_ANALYTICS_404_ASSET_NOT_FOUND");
    let grant = |include_dependencies| GrantAssetAccessRequest {
        subject: BindingSubject::Principal {
            id: teammate_id,
            kind: PrincipalKindTag::Service,
        },
        level: AccessLevel::Read,
        include_dependencies,
    };
    let private = author
        .grant(&board.summary.id, &grant(false))
        .await
        .expect_err("a private chart is never published implicitly");
    assert_eq!(
        private.problem().code,
        "WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY"
    );
    let access = author
        .grant(&board.summary.id, &grant(true))
        .await
        .expect("shares with dependencies");
    assert_eq!(access.grants.len(), 1);

    let opened = teammate
        .get(&board.summary.id)
        .await
        .expect("teammate reads");
    assert!(opened.summary.access.read && !opened.summary.access.edit);
    let ran = teammate
        .execute_dashboard(
            &board.summary.id,
            &ExecuteDashboardRequest {
                revision: None,
                panels: None,
                selections: ExecutionSelections::default(),
                variable_text: BTreeMap::new(),
            },
        )
        .await
        .expect("teammate runs the dashboard");
    assert!(
        matches!(ran.panels[0].outcome, ExecutionOutcome::Populated { .. }),
        "{:?}",
        ran.panels[0].outcome
    );
    let AnalyticsDefinition::Dashboard(definition) = opened.definition else {
        panic!("a dashboard reopens as a dashboard");
    };
    let unsaved = teammate
        .execute_dashboard_definition(&ExecuteDashboardDefinitionRequest {
            definition: Some(definition),
            preset: None,
            batches: Vec::new(),
            selections: ExecutionSelections::default(),
            family: false,
        })
        .await
        .expect("teammate runs the unsaved definition");
    assert_eq!(
        unsaved.dashboard, None,
        "an unsaved definition names no asset"
    );
    let rows = |outcome: &ExecutionOutcome| match outcome {
        ExecutionOutcome::Populated { result } => result["rows"].clone(),
        other => panic!("not populated: {other:?}"),
    };
    assert_eq!(
        rows(&unsaved.panels[0].outcome),
        rows(&ran.panels[0].outcome)
    );

    // The teammate puts the shared dashboard on their own Home; the
    // author's Home is untouched.
    assert!(
        teammate
            .home()
            .await
            .expect("home reads")
            .dashboard
            .is_none()
    );
    teammate
        .select_home(&board.summary.id)
        .await
        .expect("teammate selects the shared dashboard");
    let home = teammate.home().await.expect("home reads");
    assert_eq!(
        home.dashboard.map(|asset| asset.summary.id),
        Some(board.summary.id)
    );
    assert!(author.home().await.expect("home reads").dashboard.is_none());

    author
        .revoke(&board.summary.id, &access.grants[0].binding_id)
        .await
        .expect("grant revokes");
    let gone = teammate
        .get(&board.summary.id)
        .await
        .expect_err("revocation applies at once");
    assert_eq!(gone.problem().code, "WYRD_ANALYTICS_404_ASSET_NOT_FOUND");
    let denied = teammate
        .home()
        .await
        .expect_err("an unreadable selection is refused, not replaced by defaults");
    assert_eq!(denied.problem().code, "WYRD_ANALYTICS_404_ASSET_NOT_FOUND");
    teammate
        .reset_home()
        .await
        .expect("reset clears the pointer");
    assert!(
        teammate
            .home()
            .await
            .expect("home reads")
            .dashboard
            .is_none()
    );
}

/// A chart drawing `n` from the saved query revision `pinned`.
fn pinning(pinned: AssetRevisionRef) -> AnalyticsDefinition {
    AnalyticsDefinition::Chart(ChartDefinition {
        visualization: Visualization::Timeseries {
            x: "t".to_owned(),
            y: vec!["n".to_owned()],
            series: None,
            mark: None,
        },
        unit: None,
        query: ChartQuery::Saved(pinned),
    })
}

/// The author pages a query's 52 revisions newest first and its 51
/// references by `next_cursor`; a teammate granted the query and one chart
/// sees that one reference and 50 hidden on its single page; a cursor of
/// another collection is refused.
///
/// # Panics
/// Panics when a call fails or answers differently.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn engineer_pages_an_assets_revisions_and_references() {
    let deployment = Deployment::start().await;
    let author = Analytics::connect_with(
        &deployment.client(&deployment.key("sp-author", &["editor"]).await),
    )
    .await
    .expect("author connects");
    let teammate_account = deployment
        .server()
        .bootstrap_service("sp-teammate", &["viewer"])
        .await
        .expect("teammate bootstraps");
    let teammate = Analytics::connect_with(
        &deployment.client(
            teammate_account
                .api_key()
                .expect("teammate has an API key")
                .expose_secret(),
        ),
    )
    .await
    .expect("teammate connects");

    let saved = author
        .create(&create("requests", query(SQL)))
        .await
        .expect("query saves");
    let id = saved.summary.id;
    for base in 1..52 {
        author
            .update(
                &id,
                &UpdateAnalyticsAssetRequest {
                    base_revision: base,
                    title: format!("requests {}", base + 1),
                    description: None,
                    definition: query(SQL),
                },
            )
            .await
            .expect("query revises");
    }
    let first = author
        .revisions(&id, &AssetPageQuery::default())
        .await
        .expect("first revision page");
    assert_eq!(first.revisions.len(), 50);
    assert_eq!(first.revisions[0].revision, 52);
    let after = first.next_cursor.clone().expect("a second page");
    let second = author
        .revisions(
            &id,
            &AssetPageQuery {
                after: Some(after.clone()),
            },
        )
        .await
        .expect("second revision page");
    assert_eq!(
        second
            .revisions
            .iter()
            .map(|r| r.revision)
            .collect::<Vec<_>>(),
        [2, 1]
    );
    assert_eq!(second.next_cursor, None);

    let pinned = AssetRevisionRef { id, revision: 1 };
    let mut charts = Vec::new();
    for index in 0..51 {
        charts.push(
            author
                .create(&create(&format!("chart {index}"), pinning(pinned)))
                .await
                .expect("chart saves")
                .summary
                .id,
        );
    }
    charts.sort_by_key(wyrd_ai::analytics::AnalyticsAssetId::as_uuid);
    let page = author
        .references(&id, &AssetPageQuery::default())
        .await
        .expect("first reference page");
    assert_eq!((page.references.len(), page.hidden), (50, 0));
    let rest = author
        .references(
            &id,
            &AssetPageQuery {
                after: page.next_cursor.clone(),
            },
        )
        .await
        .expect("second reference page");
    assert_eq!(
        (rest.references.len(), rest.next_cursor.as_deref()),
        (1, None)
    );
    assert_eq!(
        page.references
            .iter()
            .chain(&rest.references)
            .map(|reference| reference.from.id)
            .collect::<Vec<_>>(),
        charts,
        "by referencing asset id"
    );

    let grant = GrantAssetAccessRequest {
        subject: BindingSubject::Principal {
            id: teammate_account.id(),
            kind: PrincipalKindTag::Service,
        },
        level: AccessLevel::Read,
        include_dependencies: true,
    };
    author
        .grant(&charts[7], &grant)
        .await
        .expect("shares one chart");
    let seen = teammate
        .references(&id, &AssetPageQuery::default())
        .await
        .expect("teammate reads the references");
    assert_eq!(seen.references.len(), 1);
    assert_eq!(seen.references[0].from.id, charts[7]);
    assert_eq!((seen.hidden, seen.next_cursor), (50, None));

    let refused = author
        .references(&id, &AssetPageQuery { after: Some(after) })
        .await
        .expect_err("a revision cursor does not continue references");
    assert_eq!(refused.problem().code, "WYRD_SPEC_400_VALIDATION");
}
