//! A tenant declares its connected repository's review policy from
//! `wyrd.toml` or a Repository Card: Wyrd verifies the repository against the
//! GitHub connection, registers only the listed Verifiers, and selects the
//! declared version only once the declaration completes.

/// Real-server and PostgreSQL cases, placed for the `pg-servers` test group.
mod pg_tests {
    use std::path::Path;

    use serde_json::json;
    use wyrd_ai::bifrost::BifrostOptions;
    use wyrd_ai::cards::{
        CardKind, CardRef, CardSelector, Cards, DeclarationReceipt, ListCardsRequest,
        ListRepositoriesRequest, ListRepositoriesResponse, RepositoryReadiness, RepositoryShow,
    };
    use wyrd_ai::cli;
    use wyrd_ai::github::{
        GithubConnection, GithubConnectionState, GithubPullRequestReviewRequest,
    };
    use wyrd_ai::verify::Execution;
    use wyrd_spec::envelope::RepositoryStatus;
    use wyrd_spec::ids::RepositoryId;
    use wyrd_spec::verification::VerificationExecutionStatus;
    use wyrd_spec::verification::execution::VerificationExecutionState;
    use wyrd_testing::WyrdTestServer;
    use wyrd_testing::github::{GithubAppMock, GithubBrowser, PullRequest};

    use crate::support::{Deployment, declare, declared, fixture};

    /// A deployment whose fixture tenant is connected to installation `101`
    /// with `acme/api` (1) and `acme/web` (2) selected, its connection
    /// handle, and the connecting administrator's key.
    ///
    /// # Panics
    /// Panics when the deployment cannot start or the connection fails.
    async fn connected() -> (GithubAppMock, Deployment, GithubConnection, String) {
        let mock = GithubAppMock::start().expect("the GitHub mock starts");
        mock.add_installation(101, &[(1, "acme/api"), (2, "acme/web")]);
        mock.add_user("octo", &[101]);
        mock.sign_in("octo");
        mock.install_target(101);
        let deployment =
            Deployment::start_with(WyrdTestServer::builder().with_github_app_for_test(&mock)).await;
        let key = deployment.key("github_admin", &["admin"]).await;
        let connection = GithubConnection::connect_with(&deployment.client(&key))
            .await
            .expect("handle connects");
        associate(&deployment, &connection, &key).await;
        (mock, deployment, connection, key)
    }

    /// Connect the fixture tenant through GitHub's pages as principal `key`.
    ///
    /// # Panics
    /// Panics when the callback does not associate.
    async fn associate(deployment: &Deployment, connection: &GithubConnection, key: &str) {
        let receipt = connection.begin().await.expect("connection begins");
        let mut browser = GithubBrowser::sign_in(
            deployment.server().base_url().expect("bound"),
            deployment.server().pg_fixture().tenant_slug(),
            key,
        )
        .await
        .expect("browser signs in");
        let answer = browser
            .open(receipt.authorization_url.as_str())
            .await
            .expect("browser navigates");
        assert_eq!(answer.status, 200, "{:?}", answer.body);
    }

    /// A checkout of the checked-in `repository_declaration` fixtures whose
    /// origin is `full_name` on the mock's host.
    ///
    /// # Panics
    /// Panics when the copy cannot be written.
    fn checkout(mock: &GithubAppMock, full_name: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("checkout directory creates");
        copy(&fixture("cards/repository_declaration"), dir.path());
        std::fs::create_dir(dir.path().join(".git")).expect(".git creates");
        std::fs::write(
            dir.path().join(".git/config"),
            format!(
                "[remote \"origin\"]\n\turl = {}{full_name}.git\n",
                mock.origin()
            ),
        )
        .expect("origin writes");
        dir
    }

    /// Copy the regular files of `from` into `to`, recursively.
    ///
    /// # Panics
    /// Panics when a file cannot be copied.
    fn copy(from: &Path, to: &Path) {
        for entry in std::fs::read_dir(from).expect("fixture reads") {
            let entry = entry.expect("fixture entry reads");
            let target = to.join(entry.file_name());
            if entry.path().is_dir() {
                std::fs::create_dir(&target).expect("fixture directory copies");
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).expect("fixture file copies");
            }
        }
    }

    /// Make `policies/<variant>.toml` the checkout's `wyrd.toml` and declare it.
    ///
    /// # Errors
    /// Returns the declaration's refusal.
    ///
    /// # Panics
    /// Panics when the policy file cannot be copied into the checkout.
    async fn declare_toml(
        cards: &Cards,
        checkout: &tempfile::TempDir,
        variant: &str,
    ) -> Result<DeclarationReceipt, wyrd_ai::WyrdError> {
        cards.declare_from_path(policy(checkout, variant)).await
    }

    /// Make `policies/<variant>.toml` the checkout's `wyrd.toml` and return
    /// its path.
    ///
    /// # Panics
    /// Panics when the policy cannot be copied.
    fn policy(checkout: &tempfile::TempDir, variant: &str) -> std::path::PathBuf {
        let toml = checkout.path().join("wyrd.toml");
        std::fs::copy(
            checkout
                .path()
                .join("policies")
                .join(format!("{variant}.toml")),
            &toml,
        )
        .expect("policy copies");
        toml
    }

    /// The served Repository status and binding count of `card`.
    ///
    /// # Panics
    /// Panics when the read fails or `card` is not a Repository.
    async fn repository(cards: &Cards, card: &CardRef) -> (RepositoryStatus, usize) {
        let status = cards
            .get(CardSelector::exact(card.clone()))
            .await
            .expect("the Repository reads")
            .status
            .expect("the Repository serves status");
        let bindings = status
            .verification
            .map_or(0, |verification| verification.binding_ids.len());
        (
            status.repository.expect("a Repository serves selection"),
            bindings,
        )
    }

    /// Minimal `wyrd.toml` declares an inferred Repository root with only
    /// its listed Verifiers, selects it once complete, reuses unchanged
    /// content, auto-versions changed content, refuses changed content at an
    /// exact pin, rolls back to an old exact version on purpose, keeps the
    /// selection over a failed declaration, and selects an empty policy
    /// without disconnecting.
    ///
    /// # Panics
    /// Panics when a declaration or selection differs from that.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn toml_policy_is_selected_only_once_declared() {
        let (mock, deployment, connection, _key) = connected().await;
        let cards = deployment.cards().await;
        let answer_check = declared(
            &declare(&cards, "cards/verify_in_real_time/answer-check.yaml").await,
            "answer-check",
        );
        let checkout = checkout(&mock, "acme/api");

        let first = declare_toml(&cards, &checkout, "minimal")
            .await
            .expect("minimal wyrd.toml declares");
        assert_eq!(first.root.kind, CardKind::Repository);
        assert_eq!(first.root.name.as_str(), "api");
        let names: Vec<_> = first
            .outcomes
            .iter()
            .map(|outcome| outcome.card_ref.name.as_str())
            .collect();
        assert_eq!(names, ["code-review", "api"], "unrelated YAML stays out");
        let (status, bindings) = repository(&cards, &first.root).await;
        assert!(status.selected);
        assert_eq!(status.selected_version.as_ref(), Some(&first.root.version));
        assert_eq!(status.full_name.as_deref(), Some("acme/api"));
        assert_eq!(bindings, 1);

        let again = declare_toml(&cards, &checkout, "minimal")
            .await
            .expect("unchanged wyrd.toml declares");
        assert_eq!(again.root, first.root, "unchanged content reuses");

        let changed = declare_toml(&cards, &checkout, "changed")
            .await
            .expect("changed wyrd.toml declares");
        assert_ne!(changed.root.version, first.root.version);
        let (status, bindings) = repository(&cards, &changed.root).await;
        assert!(status.selected);
        assert_eq!(bindings, 2);
        let (replaced, _) = repository(&cards, &first.root).await;
        assert!(
            !replaced.selected,
            "the replaced version is Active, not selected"
        );
        assert_eq!(
            replaced.selected_version,
            Some(changed.root.version.clone())
        );
        assert_eq!(
            replaced.selected_bindings, 2,
            "a replaced version names the selected version's bindings"
        );

        let pinned = declare_toml(&cards, &checkout, "pinned")
            .await
            .expect_err("changed content at an existing exact version conflicts");
        assert_eq!(pinned.code(), "WYRD_REGISTRY_409_SPEC_DRIFT");
        let missing = declare_toml(&cards, &checkout, "missing")
            .await
            .expect_err("a missing registered Verifier is refused");
        assert_eq!(missing.code(), "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY");
        assert!(repository(&cards, &changed.root).await.0.selected);
        cards
            .get(CardSelector::exact(answer_check.clone()))
            .await
            .expect("the registered dependency survives");

        let rollback = declare_toml(&cards, &checkout, "rollback")
            .await
            .expect("the old exact version declares again");
        assert_eq!(rollback.root, first.root);
        assert!(repository(&cards, &first.root).await.0.selected);
        assert!(!repository(&cards, &changed.root).await.0.selected);

        let empty = declare_toml(&cards, &checkout, "empty")
            .await
            .expect("an empty policy declares");
        assert_eq!(empty.outcomes.len(), 1);
        let (status, bindings) = repository(&cards, &empty.root).await;
        assert!(status.selected);
        assert_eq!(bindings, 0);
        assert_eq!(
            connection.get().await.expect("connection reads").state,
            GithubConnectionState::Active
        );
        deployment.shutdown().await;
    }

    /// A YAML Repository declares and selects through the same lifecycle,
    /// identified by its repository id, and its `pull_request` activation is
    /// refused on any other subject.
    ///
    /// # Panics
    /// Panics when the YAML Repository is not selected.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn yaml_repository_declares_through_the_same_lifecycle() {
        let (_mock, deployment, _connection, _key) = connected().await;
        let cards = deployment.cards().await;
        let receipt = declare(&cards, "cards/repository_declaration/repository.yaml").await;
        assert_eq!(receipt.root.kind, CardKind::Repository);
        assert_eq!(receipt.root.name.as_str(), "web");
        let (status, bindings) = repository(&cards, &receipt.root).await;
        assert!(status.selected);
        assert_eq!(status.full_name.as_deref(), Some("acme/web"));
        assert_eq!(bindings, 1);
        let off = cards
            .declare_from_path(&fixture("cards/repository_declaration/off-repository.yaml"))
            .await
            .expect_err("pull_request activates only a Repository binding");
        assert_eq!(off.code(), "WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH");
        let service = declare(&cards, "cards/verify_in_real_time/reviewed.yaml").await;
        assert_eq!(
            service.root.kind,
            CardKind::Service,
            "ordinary YAML still declares"
        );
        assert!(
            cards
                .get(CardSelector::exact(service.root.clone()))
                .await
                .expect("the Service reads back")
                .status
                .and_then(|status| status.repository)
                .is_none(),
            "a Service carries no Repository selection"
        );
        deployment.shutdown().await;
    }

    /// The Repositories listing answers each family with its selected
    /// version, `owner/name` and binding count, and the connection's
    /// undeclared repositories after it, for a reader of both. It pages,
    /// filters by repository id and readiness, hides undeclared rows from a
    /// Cards-only reader, and refuses a bad page size, a foreign cursor and
    /// a key without Card read.
    ///
    /// # Panics
    /// Panics when a page, filter or refusal differs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn the_repository_listing_joins_selection_access_and_bindings() {
        let (_mock, deployment, _connection, _key) = connected().await;
        let cards = deployment.cards().await;
        let receipt = declare(&cards, "cards/repository_declaration/repository.yaml").await;
        let rows = |page: &ListRepositoriesResponse| -> Vec<(Option<String>, Option<String>, RepositoryReadiness)> {
            page.items
                .iter()
                .map(|row| {
                    (
                        row.name.as_ref().map(ToString::to_string),
                        row.full_name.clone(),
                        row.readiness,
                    )
                })
                .collect()
        };

        let all = cards
            .repositories(&ListRepositoriesRequest::default())
            .await
            .expect("the administrator lists repositories");
        assert_eq!(
            rows(&all),
            [
                (
                    Some("web".to_owned()),
                    Some("acme/web".to_owned()),
                    RepositoryReadiness::Ready
                ),
                (
                    None,
                    Some("acme/api".to_owned()),
                    RepositoryReadiness::Undeclared
                ),
            ]
        );
        assert_eq!(
            (
                all.total,
                all.undeclared_included,
                all.next_cursor.as_deref()
            ),
            (2, true, None)
        );
        let web = &all.items[0];
        assert_eq!(web.selected_version.as_ref(), Some(&receipt.root.version));
        assert_eq!(
            (web.versions, web.bindings, web.repository_id.as_deref()),
            (1, 1, Some("2"))
        );

        let first = cards
            .repositories(&ListRepositoriesRequest {
                limit: Some(1),
                ..Default::default()
            })
            .await
            .expect("the first page lists");
        assert_eq!(first.items.len(), 1);
        let rest = cards
            .repositories(&ListRepositoriesRequest {
                limit: Some(1),
                cursor: first.next_cursor.clone(),
                ..Default::default()
            })
            .await
            .expect("the next page lists");
        assert_eq!(rows(&rest), [rows(&all)[1].clone()]);
        assert_eq!(rest.total, 2);

        let one = cards
            .repositories(&ListRepositoriesRequest {
                repository_id: Some("2".to_owned()),
                ..Default::default()
            })
            .await
            .expect("one repository lists");
        assert_eq!(rows(&one), [rows(&all)[0].clone()]);
        let undeclared = cards
            .repositories(&ListRepositoriesRequest {
                show: Some(RepositoryShow::Undeclared),
                ..Default::default()
            })
            .await
            .expect("undeclared repositories list");
        assert_eq!(rows(&undeclared), [rows(&all)[1].clone()]);

        let reader = deployment
            .scoped_key("repositories_cards_only", &["cards:read"])
            .await;
        let reader = Cards::connect_with(&deployment.client(&reader))
            .await
            .expect("the key connects")
            .repositories(&ListRepositoriesRequest::default())
            .await
            .expect("a Cards reader lists repositories");
        assert_eq!(rows(&reader), [rows(&all)[0].clone()]);
        assert!(!reader.undeclared_included);

        for (request, code) in [
            (
                ListRepositoriesRequest {
                    limit: Some(0),
                    ..Default::default()
                },
                "WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE",
            ),
            (
                ListRepositoriesRequest {
                    cursor: Some("not-a-cursor".to_owned()),
                    ..Default::default()
                },
                "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
            ),
        ] {
            let refused = cards
                .repositories(&request)
                .await
                .expect_err("the request is refused");
            assert_eq!(refused.code(), code);
        }
        let none = deployment
            .scoped_key("repositories_no_cards", &["executions:read"])
            .await;
        let refused = Cards::connect_with(&deployment.client(&none))
            .await
            .expect("the key connects")
            .repositories(&ListRepositoriesRequest::default())
            .await
            .expect_err("no Card read is refused");
        assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
        deployment.shutdown().await;
    }

    /// The remote is only a hint: an unselected repository is refused,
    /// verified name and repository_id overrides win, later inferred
    /// declarations join that family, an explicit name cannot fork it, and a
    /// provider rename keeps the family name.
    ///
    /// # Panics
    /// Panics when an identity is accepted or refused differently.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn repository_identity_is_verified_by_the_connection() {
        let (mock, deployment, connection, key) = connected().await;
        let cards = deployment.cards().await;

        let unselected = declare_toml(&cards, &checkout(&mock, "acme/vault"), "minimal")
            .await
            .expect_err("an unselected repository is refused");
        assert_eq!(
            unselected.code(),
            "WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE",
            "{unselected}"
        );

        let first = declare_toml(&cards, &checkout(&mock, "acme/web"), "named")
            .await
            .expect("explicit name and repository_id declare");
        assert_eq!(
            first.root.name.as_str(),
            "api-policy",
            "the name override wins"
        );
        assert_eq!(
            repository(&cards, &first.root).await.0.full_name.as_deref(),
            Some("acme/api"),
            "the verified repository_id override wins over the remote"
        );
        let api = checkout(&mock, "acme/api");
        let inferred = declare_toml(&cards, &api, "minimal")
            .await
            .expect("an inferred declaration joins the established family");
        assert_eq!(inferred.root.name, first.root.name);
        let named = declare_toml(&cards, &api, "other-name")
            .await
            .expect_err("a second family name is refused");
        assert_eq!(
            named.code(),
            "WYRD_REGISTRY_409_REPOSITORY_IDENTITY_CONFLICT"
        );

        mock.add_installation(101, &[(1, "acme/api-renamed"), (2, "acme/web")]);
        connection.disconnect().await.expect("connection releases");
        associate(&deployment, &connection, &key).await;
        let renamed = declare_toml(&cards, &checkout(&mock, "acme/api-renamed"), "minimal")
            .await
            .expect("the renamed repository declares");
        assert_eq!(renamed.root.name, first.root.name, "the family survives");
        assert_eq!(
            repository(&cards, &renamed.root)
                .await
                .0
                .full_name
                .as_deref(),
            Some("acme/api-renamed")
        );
        deployment.shutdown().await;
    }

    /// A declaration whose new root fails readiness after registration is
    /// refused with a typed error, the selected policy stays selected and the
    /// registered Verifiers it binds stay readable.
    ///
    /// # Panics
    /// Panics when the failed declaration succeeds or changes the selection,
    /// or the storage root cannot be broken and restored.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn failed_readiness_keeps_the_selected_policy() {
        let (mock, deployment, _connection, _key) = connected().await;
        let cards = deployment.cards().await;
        let answer_check = declared(
            &declare(&cards, "cards/verify_in_real_time/answer-check.yaml").await,
            "answer-check",
        );
        let checkout = checkout(&mock, "acme/api");
        let first = declare_toml(&cards, &checkout, "minimal")
            .await
            .expect("minimal wyrd.toml declares");

        let storage = deployment
            .server()
            .local_storage_root()
            .expect("the deployment owns local storage");
        let moved = storage.with_extension("moved");
        std::fs::rename(storage, &moved).expect("storage moves away");
        std::fs::write(storage, b"not a directory").expect("storage breaks");
        let failed = declare_toml(&cards, &checkout, "changed")
            .await
            .expect_err("a root that cannot be stored is not declared");
        assert_eq!(failed.code(), "WYRD_STORAGE_500_BACKEND", "{failed}");
        let listed = cards
            .list(ListCardsRequest {
                kind: Some(CardKind::Repository),
                name: Some(first.root.name.clone()),
                version_range: None,
                status: None,
                filter: None,
                include_prerelease: false,
                limit: None,
                cursor: None,
                order: None,
            })
            .await
            .expect("Card summaries list without storage");
        let registered = listed
            .items
            .iter()
            .find(|summary| summary.version != first.root.version)
            .expect("the refused root stays registered");

        // Restore storage except the refused root's own blob, so every other
        // Card reads while that root still cannot become ready.
        let blocked = Path::new(&deployment.server().data_tenant_id().to_string())
            .join("cards")
            .join(registered.card_uid.to_string());
        std::fs::write(moved.join(&blocked), b"blocks only the refused root")
            .expect("root blob blocks");
        std::fs::remove_file(storage).expect("broken storage removes");
        std::fs::rename(&moved, storage).expect("storage restores");
        let (status, _) = repository(&cards, &first.root).await;
        assert!(status.selected, "the old policy stays selected");
        assert_eq!(status.selected_version.as_ref(), Some(&first.root.version));
        for dependency in [answer_check, declared(&first, "code-review")] {
            cards
                .get(CardSelector::exact(dependency))
                .await
                .expect("a registered dependency stays readable");
        }
        deployment.shutdown().await;
    }

    /// Deleting the selected root's exact version deletes it like any Card:
    /// it is no longer served, no version of the family is selected in its
    /// place, and the GitHub connection and its Verifiers are untouched.
    ///
    /// # Panics
    /// Panics when the delete is refused or falls back to the old version.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn deleting_the_selected_root_selects_nothing() {
        let (mock, deployment, connection, _key) = connected().await;
        let cards = deployment.cards().await;
        let answer_check = declared(
            &declare(&cards, "cards/verify_in_real_time/answer-check.yaml").await,
            "answer-check",
        );
        let checkout = checkout(&mock, "acme/api");
        let first = declare_toml(&cards, &checkout, "minimal")
            .await
            .expect("minimal wyrd.toml declares");
        let changed = declare_toml(&cards, &checkout, "changed")
            .await
            .expect("changed wyrd.toml declares");
        assert!(repository(&cards, &changed.root).await.0.selected);

        cards
            .delete(CardSelector::exact(changed.root.clone()))
            .await
            .expect("the selected root deletes");
        let gone = cards
            .get(CardSelector::exact(changed.root.clone()))
            .await
            .expect_err("a deleted root is not served");
        assert_eq!(gone.code(), "WYRD_REGISTRY_404_CARD_NOT_FOUND", "{gone}");
        let (old, _) = repository(&cards, &first.root).await;
        assert!(
            !old.selected,
            "the old version is not selected in its place"
        );
        assert_eq!(old.selected_version, None);
        assert_eq!(
            connection.get().await.expect("connection reads").state,
            GithubConnectionState::Active
        );
        cards
            .get(CardSelector::exact(answer_check))
            .await
            .expect("the registered Verifier stays readable");
        deployment.shutdown().await;
    }

    /// `wyrd declare wyrd.toml` checks offline with the server checks
    /// labelled deferred, refuses an invalid local Verifier before resolving
    /// any credential, and declares the same selected Repository.
    ///
    /// # Panics
    /// Panics when the CLI checks, refuses or declares differently.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn cli_checks_offline_and_declares_the_policy() {
        let (mock, deployment, _connection, _key) = connected().await;
        let checkout = checkout(&mock, "acme/api");

        let report = cli::declare_check(policy(&checkout, "minimal")).expect("checks offline");
        let names: Vec<_> = report.cards.iter().map(|card| card.name.as_str()).collect();
        assert_eq!(names, ["code-review", "api"]);
        assert_eq!(
            report.deferred,
            [
                "repository_identity",
                "registered_references",
                "authorization",
                "version_assignment"
            ]
        );
        let bare = tempfile::tempdir().expect("temp directory creates");
        copy(&fixture("cards/repository_declaration"), bare.path());
        let missing = cli::declare_check(policy(&bare, "minimal"))
            .expect_err("no checkout and no override names no repository");
        assert_eq!(missing.code(), "WYRD_LOADER_400_INVALID_ENVELOPE");
        assert_eq!(
            missing.problem().details["diagnostics"][0]["code"],
            "WYRD_REGISTRY_400_REPOSITORY_IDENTITY_MISSING"
        );
        let broken = cli::declare(policy(&checkout, "broken"), None)
            .await
            .expect_err("a missing local Verifier is refused locally");
        assert_eq!(
            broken.code(),
            "WYRD_LOADER_400_INVALID_ENVELOPE",
            "{broken}"
        );

        let receipt = cli::declare(policy(&checkout, "minimal"), Some(deployment.admin()))
            .await
            .expect("wyrd declare wyrd.toml declares");
        assert_eq!(receipt.root.kind, CardKind::Repository);
        assert!(
            repository(&deployment.cards().await, &receipt.root)
                .await
                .0
                .selected
        );
        deployment.shutdown().await;
    }

    /// The binding's newest execution, read through the SDK.
    ///
    /// # Panics
    /// Panics when the binding has no execution or a read fails.
    async fn newest(
        deployment: &Deployment,
        binding: &wyrd_spec::ids::BindingId,
    ) -> VerificationExecutionState {
        let id = deployment
            .binding_status(binding)
            .await
            .last_execution_id
            .expect("the binding has an execution");
        inspect(deployment, id).await
    }

    /// Execution `id`'s status, read through the SDK.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn inspect(
        deployment: &Deployment,
        id: wyrd_ai::ExecutionId,
    ) -> VerificationExecutionState {
        Execution::connect_with(id, &deployment.admin())
            .await
            .expect("the execution handle connects")
            .status()
            .await
            .expect("the execution reads")
    }

    /// Deliver `action` on `acme/api` PR 7 from GitHub's current state.
    ///
    /// # Panics
    /// Panics when the delivery is not acknowledged.
    async fn deliver(mock: &GithubAppMock, deployment: &Deployment, action: &str) {
        let payload = mock.pull_request_event(101, 1, 7, action);
        let status = mock
            .deliver(
                deployment.server().base_url().expect("bound"),
                "pull_request",
                &payload,
            )
            .await
            .expect("delivery sends");
        assert_eq!(status, 202, "{action}");
    }

    /// An opened pull request on the declared repository admits one queued
    /// execution per binding, pinned to its base and head; a pushed head
    /// supersedes it, a fresh review request at the same head supersedes
    /// that under a key whose retry returns the same generation, and a close
    /// cancels the newest one, all still inspectable with their pins and
    /// stable cancellation codes.
    ///
    /// # Panics
    /// Panics when admission, pins or cancellation differ.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires the repository-managed Postgres journey lifecycle"]
    async fn pull_requests_admit_pinned_executions_and_supersede_them() {
        let (mock, deployment, connection, _key) = connected().await;
        let cards = deployment.cards().await;
        let checkout = checkout(&mock, "acme/api");
        let root = declare_toml(&cards, &checkout, "minimal")
            .await
            .expect("minimal wyrd.toml declares")
            .root;
        let repository = root.name.to_string();
        let binding = cards
            .get(CardSelector::exact(root))
            .await
            .expect("the Repository reads")
            .status
            .and_then(|status| status.verification)
            .expect("the Repository serves its bindings")
            .binding_ids[0];

        mock.set_pull_request(1, 7, PullRequest::open(1, "b1", "a1"));
        deliver(&mock, &deployment, "opened").await;
        let opened = newest(&deployment, &binding).await;
        assert_eq!(opened.status, VerificationExecutionStatus::Pending);
        let pins = opened.pull_request.as_ref().expect("PR pins are served");
        assert_eq!(
            (
                pins.number,
                pins.repository_id.as_str(),
                pins.base.ref_name.as_str()
            ),
            (7, "1", "main")
        );
        assert_eq!(
            (pins.base.sha.as_str(), pins.head.sha.as_str()),
            ("b1", "a1")
        );
        assert_eq!(pins.head.ref_name.as_str(), "feature");
        assert_eq!(
            pins.head_repository_id.as_ref().map(RepositoryId::as_str),
            Some("1")
        );

        mock.edit_pull_request(1, 7, |pr| pr.head_sha = "b2".to_owned());
        deliver(&mock, &deployment, "synchronize").await;
        let pushed = newest(&deployment, &binding).await;
        assert_ne!(pushed.execution_id, opened.execution_id);
        let superseded = inspect(&deployment, opened.execution_id).await;
        assert_eq!(superseded.status, VerificationExecutionStatus::Cancelled);
        assert_eq!(
            superseded.error.map(|error| error.code).as_deref(),
            Some("pull_request_superseded")
        );
        assert_eq!(
            superseded.pull_request.map(|pins| pins.head.sha).as_deref(),
            Some("a1"),
            "history keeps its pins"
        );

        let review = GithubPullRequestReviewRequest {
            host: mock.host(),
            repository_id: RepositoryId::new("1").expect("valid repository id"),
            number: 7,
        };
        let requested = connection
            .review_pull_request(&review, "rust-review-7")
            .await
            .expect("a fresh review is accepted");
        let fresh = newest(&deployment, &binding).await;
        assert_eq!(requested.executions, [fresh.execution_id]);
        let pins = fresh.pull_request.as_ref().expect("PR pins are served");
        assert_eq!(pins.head.sha, "b2");
        assert_eq!(
            connection
                .review_pull_request(&review, "rust-review-7")
                .await
                .expect("the retry is accepted"),
            requested,
            "a retry of the key returns the same generation"
        );
        assert_eq!(
            inspect(&deployment, pushed.execution_id).await.status,
            VerificationExecutionStatus::Cancelled,
            "the fresh review supersedes the pushed head's set"
        );
        deployment
            .server()
            .flush_bifrost()
            .await
            .expect("rows publish");
        let reviews: Vec<serde_json::Value> =
            wyrd_ai::Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
                .await
                .expect("Bifrost connects")
                .sql_as(
                    "SELECT generation, request_key, delivery_id IS NOT NULL AS delivered, \
                     repository_policy_ref['name'] AS repository, \
                     execution_id AS member, \
                     verifier_ref['kind'] AS verifier_kind, \
                     admission_disposition AS disposition \
                     FROM bifrost.github.pull_request_reviews \
                     WHERE pr_number = 7 ORDER BY observed_at",
                    &[],
                )
                .await
                .expect("review generations read back");
        assert_eq!(
            reviews
                .iter()
                .map(|row| (row["delivered"].clone(), row["request_key"].clone()))
                .collect::<Vec<_>>(),
            [
                (json!(true), json!(null)),
                (json!(true), json!(null)),
                (json!(false), json!("rust-review-7")),
            ],
            "each admission records one generation, and the retry adds none"
        );
        assert_eq!(
            reviews[2],
            json!({
                "generation": requested.generation.to_string(),
                "request_key": "rust-review-7",
                "delivered": false,
                "repository": repository,
                "member": fresh.execution_id.to_string(),
                "verifier_kind": "Verifier",
                "disposition": "reserved",
            }),
            "each member row freezes the Repository ref and its own execution"
        );

        mock.edit_pull_request(1, 7, |pr| pr.open = false);
        deliver(&mock, &deployment, "closed").await;
        let closed = inspect(&deployment, fresh.execution_id).await;
        assert_eq!(closed.status, VerificationExecutionStatus::Cancelled);
        assert_eq!(
            closed.error.map(|error| error.code).as_deref(),
            Some("pull_request_closed")
        );
    }
}
