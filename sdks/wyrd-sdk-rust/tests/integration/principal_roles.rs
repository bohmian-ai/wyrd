//! A tenant administrator discovers principals and binds and unbinds their
//! scoped roles through `Principals`; each change reaches the principal's
//! next request.
//! One stable Service account runs every release of its family, each run
//! keeping its own exact root.

use std::collections::BTreeSet;
use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::json;
use wyrd_ai::auth::{
    AccessQuery, AccessSummary, AccountAuthentication, BindingSubject, CreateRoleBindingRequest,
    CreateServicePrincipalRequest, CreateUserInvitationRequest, CreateUserRequest,
    CredentialListQuery, GrantSource, PermissionScope, PrincipalId, PrincipalKindTag,
    PrincipalQuery, Principals, RevokePrincipalRequest, RoleQuery, ScopedRoleAssignment,
    SecretBearer, WorkloadFamily, WorkloadKind, WorkloadRestriction,
};
use wyrd_ai::bifrost::{BifrostOptions, QueryParam};
use wyrd_ai::cards::Cards;
use wyrd_ai::observe::Run;
use wyrd_ai::state::WyrdState;
use wyrd_ai::{Bifrost, WyrdError};
use wyrd_testing::Bootstrap;
use wyrd_testing::principal::within_propagation;
use wyrd_testing::server::WyrdTestServer;

use crate::support::{Deployment, declare, fixture, pull, runtime_account};

/// A tenant-wide query over a built-in table, which `workload` permits.
const TENANT_WIDE: &str = "SELECT COUNT(*) AS n FROM bifrost.drift.observations";

/// A Card only an author can register.
const AUTHORED: &str = "cards/gateway_inference/ask-prompt.yaml";

/// One `COUNT(*)` result.
#[derive(Debug, Deserialize)]
struct Count {
    /// The counted rows.
    n: i64,
}

/// Each grant's `(role, source)`, in the summary's order.
fn grants(access: &AccessSummary) -> Vec<(&str, &GrantSource)> {
    access
        .grants
        .iter()
        .map(|grant| (grant.role.as_str(), &grant.source))
        .collect()
}

/// A request binding `role` tenant-wide to the Service or User `id`.
fn bind_all(id: PrincipalId, kind: PrincipalKindTag, role: &str) -> CreateRoleBindingRequest {
    CreateRoleBindingRequest {
        subject: BindingSubject::Principal { id, kind },
        role: role.to_owned(),
        scope: PermissionScope::All,
    }
}

/// A deployment with a new Service account holding only `workload`, its
/// principal id, and its first key.
///
/// # Panics
/// Panics when the account cannot be created.
async fn service_principal() -> (Deployment, PrincipalId, String) {
    let deployment = Deployment::start().await;
    let created = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects")
        .create_service_principal(&CreateServicePrincipalRequest {
            name: "observed-service-runtime".to_owned(),
            assignments: vec![ScopedRoleAssignment::tenant("workload")],
            description: None,
            workload_restriction: None,
        })
        .await
        .expect("the Service account is created");
    let key = created.credential.expose().to_owned();
    (deployment, created.principal_id, key)
}

/// Register [`AUTHORED`] as the principal holding `key`, through a fresh
/// client so the call carries the principal's next token.
///
/// # Errors
/// Returns the server's refusal of the key's exchange, the registration
/// error, or `WYRD_PERMISSION_403_DENIED_RBAC` when the principal's Roles do
/// not include Card authoring.
async fn author(deployment: &Deployment, key: &str) -> Result<(), WyrdError> {
    Cards::connect_with(&deployment.client(key))
        .await?
        .declare_from_path(&fixture(AUTHORED))
        .await
        .map(|_| ())
}

/// A new Service key holds direct `workload`: it queries but cannot author
/// until an administrator binds `editor`, and the unbind reaches its next
/// request. A repeated bind returns the same binding.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn bound_editor_reaches_the_next_request_until_unbound() {
    let (deployment, principal, key) = service_principal().await;
    let principals = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");

    let held = principals
        .access(&principal, &AccessQuery::default())
        .await
        .expect("access reads");
    assert_eq!(held.kind, PrincipalKindTag::Service);
    assert_eq!(grants(&held), [("workload", &GrantSource::Direct)]);
    let counted: Vec<Count> =
        Bifrost::connect_with(&deployment.client(&key), BifrostOptions::default())
            .await
            .expect("Bifrost connects")
            .sql_as(TENANT_WIDE, &[])
            .await
            .expect("workload queries tenant-wide");
    assert_eq!(counted.len(), 1);
    assert!(counted[0].n >= 0);
    let refused = author(&deployment, &key)
        .await
        .expect_err("workload cannot author");
    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    let editor = bind_all(principal, PrincipalKindTag::Service, "editor");
    let granted = principals
        .bind(&editor)
        .await
        .expect("the administrator binds editor");
    assert_eq!(granted.scope, PermissionScope::All);
    let again = principals
        .bind(&editor)
        .await
        .expect("a repeat bind succeeds");
    assert_eq!(again.id, granted.id);
    let held = principals
        .access(&principal, &AccessQuery::default())
        .await
        .expect("access reads");
    assert_eq!(
        grants(&held),
        [
            ("workload", &GrantSource::Direct),
            ("editor", &GrantSource::Direct)
        ]
    );
    author(&deployment, &key)
        .await
        .expect("editor authors at its next request");

    principals
        .unbind(&granted.id)
        .await
        .expect("the administrator unbinds editor");
    let held = principals
        .access(&principal, &AccessQuery::default())
        .await
        .expect("access reads");
    assert_eq!(grants(&held), [("workload", &GrantSource::Direct)]);
    let refused = author(&deployment, &key)
        .await
        .expect_err("the unbind reaches the next request");
    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    deployment.shutdown().await;
}

/// An open query stream stops once its caller loses the grant it was
/// admitted under: after the administrator unbinds the Service's only role
/// and a fresh request observes the loss, the stream fails instead of
/// delivering the rest of its rows or a success terminal. Batches already
/// delivered are not retracted.
///
/// # Panics
/// Panics when a step fails, the stream completes, or the loss never
/// propagates.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn an_open_stream_stops_once_its_grant_is_removed() {
    const ROWS: i64 = 10_000 * 10_000;
    let (deployment, principal, key) = service_principal().await;
    let principals = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let bifrost = Bifrost::connect_with(&deployment.client(&key), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let mut stream = bifrost
        .stream(
            "SELECT a.v FROM (SELECT unnest(range(0, 10000)) AS v) a \
             CROSS JOIN (SELECT unnest(range(0, 10000)) AS v) b \
             LEFT JOIN bifrost.drift.observations o ON FALSE",
            &[],
            None,
        )
        .await
        .expect("the stream opens");
    let mut delivered = stream
        .next_batch()
        .await
        .expect("the first batch decodes")
        .expect("the stream has a first batch")
        .num_rows();

    let held = principals
        .access(&principal, &AccessQuery::default())
        .await
        .expect("access reads");
    principals
        .unbind(&held.grants[0].binding_id)
        .await
        .expect("the administrator unbinds workload");
    let refused = within_propagation(
        &Some("WYRD_VALA_403_QUERY_FORBIDDEN".to_owned()),
        || async {
            bifrost
                .sql(TENANT_WIDE, &[])
                .await
                .err()
                .map(|error| WyrdError::from(error).code().to_owned())
        },
    )
    .await;
    assert_eq!(refused.as_deref(), Some("WYRD_PERMISSION_403_DENIED_RBAC"));

    let stopped = loop {
        match stream.next_batch().await {
            Ok(Some(batch)) => delivered += batch.num_rows(),
            Ok(None) => break None,
            Err(error) => break Some(WyrdError::from(error)),
        }
    };
    let stopped = stopped.expect("the stream fails instead of completing");
    assert!(
        i64::try_from(delivered).expect("row count fits") < ROWS,
        "{delivered} rows delivered"
    );
    assert!(stream.terminal().is_none(), "{stopped:?}");
    deployment.shutdown().await;
}

/// The Service's own key, which is no tenant administrator, can neither
/// bind nor unbind a role.
///
/// # Panics
/// Panics when a write succeeds or is refused with another code.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn only_a_tenant_admin_assigns_roles() {
    let (deployment, principal, key) = service_principal().await;
    let admin = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let workload_binding = admin
        .access(&principal, &AccessQuery::default())
        .await
        .expect("access reads")
        .grants[0]
        .binding_id;
    let principals = Principals::connect_with(&deployment.client(&key))
        .await
        .expect("handle connects");

    let granted = principals
        .bind(&bind_all(principal, PrincipalKindTag::Service, "editor"))
        .await
        .expect_err("a workload cannot bind");
    let revoked = principals
        .unbind(&workload_binding)
        .await
        .expect_err("a workload cannot unbind");

    assert_eq!(granted.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(revoked.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    deployment.shutdown().await;
}

/// A tenant administrator creates a local User holding a scoped role and
/// invites another with one; policy, duplicate and unknown-role inputs are
/// refused, and a workload that is no administrator can do neither.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn administrators_create_and_invite_users() {
    let (deployment, _, key) = service_principal().await;
    let admin = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let request = |username: &str, password: &str, role: &str| CreateUserRequest {
        username: username.to_owned(),
        password: SecretBearer::new(password.to_owned()),
        assignments: vec![ScopedRoleAssignment::tenant(role)],
    };

    let created = admin
        .create_user(&request("Development", "development harbor", "admin"))
        .await
        .expect("an administrator creates a User");
    assert_eq!(created.username, "development");
    let access = admin
        .access(&created.principal_id, &AccessQuery::default())
        .await
        .expect("access reads");
    assert_eq!(grants(&access), [("admin", &GrantSource::Direct)]);
    for (refused, why) in [
        (
            request("development", "development harbor", "admin"),
            "a taken username",
        ),
        (
            request("short", "amber kestrel9", "admin"),
            "a password under fifteen characters",
        ),
        (
            request("unknown", "development harbor", "no-such-role"),
            "an unknown role",
        ),
    ] {
        let error = admin.create_user(&refused).await.expect_err(why);
        assert_eq!(error.code(), "WYRD_SPEC_400_VALIDATION", "{why}");
    }

    let invited = admin
        .invite_user(&CreateUserInvitationRequest {
            recipients: vec!["ada@example.test".to_owned()],
            assignments: vec![ScopedRoleAssignment::tenant("editor")],
        })
        .await
        .expect("an administrator invites");
    let [invited] = invited.invitations.as_slice() else {
        panic!("one recipient yields one invitation");
    };
    assert_eq!(invited.invitation.recipient, "ada@example.test");
    assert_eq!(
        invited.invitation.assignments,
        [ScopedRoleAssignment::tenant("editor")]
    );
    let (page, code) = invited
        .invitation_link
        .expose()
        .split_once("#invitation=")
        .expect("the code rides in the link fragment");
    assert!(page.ends_with("/signup"), "{page}");
    assert_eq!(code.len(), 43);

    let workload = Principals::connect_with(&deployment.client(&key))
        .await
        .expect("handle connects");
    let create = workload
        .create_user(&request("intruder", "development harbor", "admin"))
        .await
        .expect_err("a workload cannot create Users");
    let invite = workload
        .invite_user(&CreateUserInvitationRequest {
            recipients: vec!["mallory@example.test".to_owned()],
            assignments: vec![ScopedRoleAssignment::tenant("admin")],
        })
        .await
        .expect_err("a workload cannot invite");
    assert_eq!(create.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(invite.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    deployment.shutdown().await;
}

/// A signed-in user discovered by email keeps its identity-provider binding
/// beside a direct binding of the same role; unbinding removes only the
/// direct one.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn direct_and_idp_user_assignments_coexist() {
    let deployment = Deployment::start().await;
    let Bootstrap::User { id, .. } = deployment
        .server()
        .bootstrap_user("pr-person", &["viewer"])
        .await
        .expect("user signs in")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let principals = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");

    let page = principals
        .list(&PrincipalQuery {
            email: Some("pr-person@test.wyrd".to_owned()),
            ..PrincipalQuery::default()
        })
        .await
        .expect("discovery lists");
    assert_eq!(page.principals.len(), 1);
    assert_eq!(page.principals[0].principal_id, id);
    assert_eq!(page.principals[0].kind, PrincipalKindTag::User);
    assert_eq!(page.next, None);

    let granted = principals
        .bind(&bind_all(id, PrincipalKindTag::User, "viewer"))
        .await
        .expect("the administrator binds viewer directly");
    let access = principals
        .access(&id, &AccessQuery::default())
        .await
        .expect("access reads");
    assert_eq!(
        grants(&access),
        [
            ("viewer", &GrantSource::Provider),
            ("viewer", &GrantSource::Direct)
        ]
    );
    principals
        .unbind(&granted.id)
        .await
        .expect("the administrator unbinds viewer");
    let access = principals
        .access(&id, &AccessQuery::default())
        .await
        .expect("access reads");
    assert_eq!(grants(&access), [("viewer", &GrantSource::Provider)]);
    deployment.shutdown().await;
}

/// An administrator reads each principal's sign-in method and scoped Roles,
/// pages Role holders with status counts over the whole filter set, and
/// reads each Role's description and member count; a custom Role's
/// description is set and cleared through its PUT and a built-in's is
/// read-only. Another tenant's Role holders appear in neither. Roles page
/// 50 at a time by literal, case-insensitive name prefix, a cursor continues
/// only its own search, and an exact name beyond the first page resolves and
/// is edited. An account's grants page 50 at a time while every page carries
/// the complete permissions, including those of a later page's grant.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn administrators_read_people_roles_and_counts() {
    use wyrd_ai::auth::{Operation, PrincipalStatusCounts, PutRoleRequest};

    let deployment = Deployment::start().await;
    let admin = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let operations = vec![
        serde_json::from_value::<Operation>(json!({"resource": "cards", "action": "read"}))
            .expect("operation parses"),
    ];
    let role = admin
        .put_role(
            "ledger_reader",
            &PutRoleRequest {
                operations: operations.clone(),
                description: Some("Reads ledger Cards".to_owned()),
            },
        )
        .await
        .expect("the custom role is stored");
    assert_eq!(role.description.as_deref(), Some("Reads ledger Cards"));
    assert_eq!(role.member_count, 0);

    let server = deployment.server();
    let mut holders = Vec::new();
    for name in ["ledger-ann", "ledger-bo"] {
        let Bootstrap::User { id, .. } = server
            .bootstrap_user(name, &["ledger_reader"])
            .await
            .expect("user signs in")
        else {
            panic!("user bootstrap returned a machine principal");
        };
        holders.push(id);
    }
    let created = admin
        .create_service_principal(&CreateServicePrincipalRequest {
            name: "ledger-service".to_owned(),
            assignments: vec![ScopedRoleAssignment::tenant("workload")],
            description: None,
            workload_restriction: None,
        })
        .await
        .expect("the Service account is created");
    let ledger: PermissionScope = serde_json::from_value(
        json!({ "card": { "family": { "kind": "Prompt", "name": "ledger" } } }),
    )
    .expect("scope parses");
    admin
        .bind(&CreateRoleBindingRequest {
            subject: BindingSubject::Principal {
                id: created.principal_id,
                kind: PrincipalKindTag::Service,
            },
            role: "ledger_reader".to_owned(),
            scope: ledger.clone(),
        })
        .await
        .expect("the Service is bound at the ledger family");
    holders.push(created.principal_id);

    let other = Principals::connect_with(
        &deployment.client(&deployment.other_tenant_admin("ledger-other").await),
    )
    .await
    .expect("handle connects");
    other
        .put_role(
            "ledger_reader",
            &PutRoleRequest {
                operations: operations.clone(),
                description: Some("Another tenant's".to_owned()),
            },
        )
        .await
        .expect("the other tenant stores its role");
    other
        .create_service_principal(&CreateServicePrincipalRequest {
            name: "ledger-stranger".to_owned(),
            assignments: vec![ScopedRoleAssignment::tenant("ledger_reader")],
            description: None,
            workload_restriction: None,
        })
        .await
        .expect("the other tenant's holder is created");

    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = admin
            .list(&PrincipalQuery {
                role: Some("ledger_reader".to_owned()),
                limit: Some(1),
                after,
                ..PrincipalQuery::default()
            })
            .await
            .expect("the role filter lists");
        assert_eq!(
            page.counts,
            PrincipalStatusCounts {
                active: 3,
                suspended: 0
            },
            "counts span every page and exclude the other tenant"
        );
        seen.extend(page.principals);
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    let ids: BTreeSet<_> = seen
        .iter()
        .map(|item| item.principal_id.as_uuid())
        .collect();
    assert_eq!(
        ids,
        holders
            .iter()
            .map(PrincipalId::as_uuid)
            .collect::<BTreeSet<_>>()
    );
    for item in &seen {
        if item.kind == PrincipalKindTag::Service {
            assert_eq!(item.authentication, None, "a Service has no human method");
            assert_eq!(
                item.roles,
                [
                    ScopedRoleAssignment {
                        role: "ledger_reader".to_owned(),
                        scope: ledger.clone(),
                    },
                    ScopedRoleAssignment::tenant("workload"),
                ]
            );
        } else {
            assert_eq!(item.authentication, Some(AccountAuthentication::Sso));
            assert_eq!(item.display_name, None);
            assert_eq!(item.roles, [ScopedRoleAssignment::tenant("ledger_reader")]);
        }
    }
    let none = admin
        .list(&PrincipalQuery {
            role: Some("no_such_role".to_owned()),
            ..PrincipalQuery::default()
        })
        .await
        .expect("an unheld role lists");
    assert!(none.principals.is_empty());
    assert_eq!(none.counts, PrincipalStatusCounts::default());

    let roles = admin
        .roles(&RoleQuery::default())
        .await
        .expect("roles list")
        .roles;
    let reader = roles
        .iter()
        .find(|role| role.name == "ledger_reader")
        .expect("custom role listed");
    assert_eq!(reader.member_count, 3);
    assert_eq!(reader.description.as_deref(), Some("Reads ledger Cards"));
    let viewer = roles
        .iter()
        .find(|role| role.name == "viewer")
        .expect("built-in listed");
    assert!(viewer.builtin);
    assert_eq!(
        viewer.description.as_deref(),
        Some("Read Cards, executions, artifacts and tables")
    );
    for index in 0..55 {
        admin
            .put_role(
                &format!("ledger_page_{index:02}"),
                &PutRoleRequest {
                    operations: operations.clone(),
                    description: None,
                },
            )
            .await
            .expect("a paged role is stored");
    }
    let first = admin
        .roles(&RoleQuery {
            q: Some("LEDGER_PAGE_".to_owned()),
            ..RoleQuery::default()
        })
        .await
        .expect("the first matching page lists");
    assert_eq!(first.roles.len(), 50, "a page holds 50 roles");
    let after = first.next_cursor.expect("more matching roles remain");
    let rest = admin
        .roles(&RoleQuery {
            q: Some("ledger_page_".to_owned()),
            after: Some(after.clone()),
            ..RoleQuery::default()
        })
        .await
        .expect("the next matching page lists");
    assert_eq!(
        first
            .roles
            .iter()
            .chain(&rest.roles)
            .map(|role| role.name.as_str())
            .collect::<Vec<_>>(),
        (0..55)
            .map(|index| format!("ledger_page_{index:02}"))
            .collect::<Vec<_>>(),
        "the pages hold every match once, in name order"
    );
    assert_eq!(rest.next_cursor, None);
    let elsewhere = admin
        .roles(&RoleQuery {
            q: Some("ledger_".to_owned()),
            after: Some(after),
            ..RoleQuery::default()
        })
        .await
        .expect_err("a cursor continues only its own search");
    assert_eq!(elsewhere.code(), "WYRD_SPEC_400_VALIDATION");
    let exact = admin
        .roles(&RoleQuery {
            name: Some("ledger_page_54".to_owned()),
            ..RoleQuery::default()
        })
        .await
        .expect("an exact name beyond the first page resolves");
    assert_eq!(exact.roles.len(), 1);
    assert_eq!(exact.roles[0].name, "ledger_page_54");
    let late = admin
        .put_role(
            "ledger_page_54",
            &PutRoleRequest {
                operations: operations.clone(),
                description: Some("Edited beyond the first page".to_owned()),
            },
        )
        .await
        .expect("a role beyond the first page is edited");
    assert_eq!(
        late.description.as_deref(),
        Some("Edited beyond the first page")
    );

    for family in 0..49 {
        let scope: PermissionScope = serde_json::from_value(json!({
            "card": { "family": { "kind": "Prompt", "name": format!("ledger-{family:02}") } }
        }))
        .expect("scope parses");
        admin
            .bind(&CreateRoleBindingRequest {
                subject: BindingSubject::Principal {
                    id: created.principal_id,
                    kind: PrincipalKindTag::Service,
                },
                role: "ledger_reader".to_owned(),
                scope,
            })
            .await
            .expect("a family grant is bound");
    }
    admin
        .bind(&bind_all(
            created.principal_id,
            PrincipalKindTag::Service,
            "editor",
        ))
        .await
        .expect("a final grant is bound");
    let page = admin
        .access(&created.principal_id, &AccessQuery::default())
        .await
        .expect("the first grant page reads");
    assert_eq!(page.grants.len(), 50);
    let next = admin
        .access(
            &created.principal_id,
            &AccessQuery {
                after: page.next_cursor.clone(),
            },
        )
        .await
        .expect("the next grant page reads");
    assert_eq!(next.next_cursor, None);
    assert_eq!(
        grants(&next).last().map(|grant| grant.0),
        Some("editor"),
        "the last binding is on the later page"
    );
    assert!(grants(&page).iter().all(|grant| grant.0 != "editor"));
    assert_eq!(
        page.permissions, next.permissions,
        "every page carries the complete permissions"
    );
    let editor_permissions = &next.grants.last().expect("editor grant").permissions;
    assert!(
        editor_permissions
            .iter()
            .all(|permission| page.permissions.contains(permission)),
        "the first page's permissions include a later page's grant"
    );

    let cleared = admin
        .put_role(
            "ledger_reader",
            &PutRoleRequest {
                operations: operations.clone(),
                description: None,
            },
        )
        .await
        .expect("the description clears");
    assert_eq!(cleared.description, None);
    assert_eq!(cleared.member_count, 3);
    let refused = admin
        .put_role(
            "viewer",
            &PutRoleRequest {
                operations,
                description: Some("Mine now".to_owned()),
            },
        )
        .await
        .expect_err("a built-in description is read-only");
    assert_eq!(refused.code(), "WYRD_SPEC_400_VALIDATION");
    deployment.shutdown().await;
}

/// A local User reads their own profile and key metadata, page by page,
/// through their own restricted key, and revokes it; the key never carries
/// more than its ceiling and a Service is never given a human profile.
///
/// # Panics
/// Panics when the deployment fails to start or any expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn users_manage_personal_keys() {
    let deployment = Deployment::start().await;
    let ceiling = [
        "personal_credentials:write",
        "cards:read",
        "personal_credentials:read",
    ];
    let (user, key) = deployment
        .server()
        .bootstrap_user_key("keeper", &["editor"], &ceiling)
        .await
        .expect("a local User creates a key");
    let own = Principals::connect_with(&deployment.client(key.expose_secret()))
        .await
        .expect("handle connects");

    let me = own.me().await.expect("the User reads their profile");
    assert_eq!(me.principal_id, user);
    assert_eq!(me.principal_kind, PrincipalKindTag::User);
    assert_eq!(me.username.as_deref(), Some("keeper"));
    assert_eq!(me.authentication, AccountAuthentication::Password);
    assert_eq!(
        me.display_name, None,
        "a password User has no provider name"
    );
    assert_eq!(me.email, None, "this local User has no email");
    assert_eq!(
        me.permissions,
        [
            "cards:read",
            "personal_credentials:read",
            "personal_credentials:write"
        ]
    );

    let page = own
        .list_credentials_page(&user, CredentialListQuery::default())
        .await
        .expect("the User pages their keys");
    assert_eq!(page.next_cursor, None);
    let [listed] = page.credentials.as_slice() else {
        panic!("one key: {page:?}");
    };
    assert_eq!(listed.name.as_deref(), Some("keeper"));
    assert_eq!(
        listed.permission_ceiling.as_deref(),
        Some(&me.permissions[..])
    );
    assert!(listed.expires_at.is_some());
    let unpaged = own
        .list_credentials(&user)
        .await
        .expect_err("a User lists their keys page by page");
    assert_eq!(unpaged.code(), "WYRD_SPEC_400_VALIDATION");
    let issued = own
        .issue_credential(&user)
        .await
        .expect_err("a User key is created only from a recent sign-in");
    assert_eq!(issued.status(), 400);

    // More than a page of keys created in one instant pages exactly once.
    let mut expected: BTreeSet<_> = deployment
        .server()
        .seed_user_keys(user, 105)
        .await
        .expect("keys seed")
        .into_iter()
        .collect();
    expected.insert(listed.id);
    let mut seen = BTreeSet::new();
    let mut cursor = None;
    loop {
        let page = own
            .list_credentials_page(
                &user,
                CredentialListQuery {
                    limit: Some(100),
                    cursor,
                },
            )
            .await
            .expect("the User pages their keys");
        assert!(page.credentials.len() <= 100);
        for key in &page.credentials {
            assert!(seen.insert(key.id), "{} listed twice", key.id);
        }
        let Some(next) = page.next_cursor else { break };
        cursor = Some(next);
    }
    assert_eq!(seen, expected);

    let admin = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let complete = admin
        .list_credentials(&user)
        .await
        .expect("an administrator lists completely");
    assert_eq!(
        complete
            .credentials
            .iter()
            .map(|key| key.id)
            .collect::<BTreeSet<_>>(),
        expected
    );
    let service = admin
        .me()
        .await
        .expect_err("a Service has no human profile");
    assert_eq!(service.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    own.revoke_credential(&user, listed.id)
        .await
        .expect("the User revokes their key");
    let revoked = Principals::connect_with(&deployment.client(key.expose_secret()))
        .await
        .expect_err("a revoked key no longer exchanges");
    assert_eq!(revoked.status(), 401);
    deployment.shutdown().await;
}

/// Access-token lifetime of the stable-account story: five seconds longer
/// than the client's 30-second refresh skew, so a cached token is renewed
/// after [`PAST_REUSE_WINDOW`].
const ACCESS_TTL: chrono::Duration = chrono::Duration::seconds(35);

/// Wait after which a cached token is inside the refresh skew.
const PAST_REUSE_WINDOW: Duration = Duration::from_secs(6);

/// One `bifrost.drift.observations` row's subject and run.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Observed {
    /// The observed Card.
    subject_card_uid: String,
    /// The run the sample belongs to.
    run_id: String,
}

/// Submit one `observed-drift` latency sample for `run`'s Model.
///
/// # Panics
/// Panics when the submission is refused.
async fn observe(run: &Run) {
    run.for_card("model")
        .expect("model view resolves")
        .observe()
        .submit("observed-drift", json!({ "latency": 12.5 }))
        .await
        .expect("the sample is submitted");
}

/// One administrator-provisioned Service account runs two releases of its
/// family: it is restricted to the family, a second account cannot claim the
/// family, one client of its key drives a state per release concurrently and
/// across token renewal with each run's samples landing on the shared Model,
/// a root of another family is refused, and revoking the account ends every
/// exchange of its key.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn stable_accounts_preserve_execution_identity() {
    let deployment =
        Deployment::start_with(WyrdTestServer::builder().with_access_ttl(ACCESS_TTL)).await;
    let cards = deployment.cards().await;
    declare(&cards, "cards/observe_a_run/observed-model.yaml").await;
    let first = declare(&cards, "cards/observe_a_run/observed-service.yaml").await;
    let second = declare(&cards, "cards/observe_a_run/observed-service-2.yaml").await;
    let (first_bundle, second_bundle) = (
        pull(&cards, &first.root).await,
        pull(&cards, &second.root).await,
    );
    let admin = deployment.admin();
    let principals = Principals::connect_with(&admin)
        .await
        .expect("handle connects");
    let (account, key) = runtime_account(&admin, &first.root).await;
    let family = WorkloadRestriction::Family(WorkloadFamily {
        kind: WorkloadKind::Service,
        name: first.root.name.clone(),
    });

    let listed = principals
        .list(&PrincipalQuery {
            name: Some("observed-service-runtime".to_owned()),
            ..PrincipalQuery::default()
        })
        .await
        .expect("principals list")
        .principals;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].principal_id, account);
    assert_eq!(listed[0].workload_restriction.as_ref(), Some(&family));
    let spare = principals
        .create_service_principal(&CreateServicePrincipalRequest {
            name: "spare-runtime".to_owned(),
            assignments: vec![ScopedRoleAssignment::tenant("workload")],
            description: None,
            workload_restriction: Some(WorkloadRestriction::Unrestricted),
        })
        .await
        .expect("an unrestricted account is created");
    let conflict = principals
        .set_workload_restriction(&spare.principal_id, &family)
        .await
        .expect_err("the family already has its runtime account");
    assert_eq!(conflict.code(), "WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT");

    let client = deployment.client(&key);
    let states = [&first_bundle, &second_bundle].map(|bundle| {
        WyrdState::from_path_with(bundle.path().join("bundle"), client.clone())
            .expect("bundle loads offline")
    });
    for state in &states {
        state.start_bifrost().await.expect("Bifrost starts");
    }
    let runs = [states[0].run(), states[1].run()];
    tokio::join!(observe(&runs[0]), observe(&runs[1]));
    tokio::time::sleep(PAST_REUSE_WINDOW).await;
    tokio::join!(observe(&runs[0]), observe(&runs[1]));
    for state in &states {
        state.shutdown().await.expect("samples drain");
    }
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let model = states[0]
        .card_ref("model")
        .expect("model resolves")
        .uid
        .clone()
        .expect("hydrated Card carries its UID")
        .to_string();
    let bifrost = Bifrost::connect_with(&admin, BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    for run in &runs {
        let run_id = run.run_id().to_string();
        let rows: Vec<Observed> = bifrost
            .sql_as(
                "SELECT subject_card_uid, run_id FROM bifrost.drift.observations WHERE run_id = $1",
                &[QueryParam::String(run_id.clone())],
            )
            .await
            .expect("rows read back");
        let expected = Observed {
            subject_card_uid: model.clone(),
            run_id,
        };
        assert_eq!(rows, [expected.clone(), expected]);
    }

    let foreign = states[0]
        .card_ref("agent")
        .expect("agent resolves")
        .uid
        .clone()
        .expect("hydrated Card carries its UID");
    let refused = client
        .for_workload(foreign)
        .access_token()
        .await
        .expect_err("a root outside the family is refused");
    assert_eq!(refused.code(), "WYRD_AUTH_401_WORKLOAD_UID_REFUSED");

    principals
        .revoke_principal(
            &account,
            &RevokePrincipalRequest {
                principal_kind: PrincipalKindTag::Service,
                reason: "the Service is retired".to_owned(),
            },
        )
        .await
        .expect("the account is revoked");
    let revoked = deployment
        .client(&key)
        .access_token()
        .await
        .expect_err("a revoked account's key no longer exchanges");
    assert_eq!(revoked.code(), "WYRD_AUTH_401_API_KEY_INVALID");
    deployment.shutdown().await;
}

/// A local User's saved CLI login: the client built from it, and the
/// config home that keeps it alive.
struct SignedIn {
    /// Client reading the saved login.
    client: wyrd_ai::WyrdClient,
    /// The server's human login driver.
    sso: wyrd_testing::human_login::HumanSso,
    /// Private config home holding the saved login.
    config: tempfile::TempDir,
}

/// Signs `username` in with `password` through the CLI device login, with no
/// identity provider, and returns a client of the saved login.
///
/// # Panics
/// Panics when the login cannot be saved or the client cannot be built.
async fn signed_in(deployment: &Deployment, username: &str, password: &str) -> SignedIn {
    use wyrd_testing::human_login::{FIXTURE_TENANT_SLUG, HumanSso};

    let sso = HumanSso::with_public_origin(
        deployment
            .server()
            .base_url()
            .expect("bound server has a URL"),
        deployment.server().public_origin(),
    );
    let config = wyrd_testing::human_login::private_config_home();
    sso.save_local_login(config.path(), FIXTURE_TENANT_SLUG, username, password)
        .await;
    SignedIn {
        client: saved_client(deployment, config.path()),
        sso,
        config,
    }
}

/// A fresh client reading the saved login under `config_home`, holding no
/// access token of its own.
///
/// # Panics
/// Panics when the client cannot be built.
fn saved_client(deployment: &Deployment, config_home: &std::path::Path) -> wyrd_ai::WyrdClient {
    use wyrd_ai::config::ClientConfig;
    use wyrd_ai::environment::Environment;
    use wyrd_ai::{GlobalConfig, WyrdClient};

    let mut saved = ClientConfig::from_environment(
        Environment::from([(
            "WYRD_CONFIG_HOME",
            config_home.to_str().expect("UTF-8 config home"),
        )]),
        &GlobalConfig::default(),
        deployment.server().base_url(),
        None,
    );
    saved.grpc.endpoint = deployment
        .server()
        .grpc_url()
        .expect("bound server has a gRPC URL");
    WyrdClient::with_config(saved).expect("client builds")
}

/// Viewer bound at the `code-review` Verifier family lets a local User, signed
/// in through the CLI device login with no identity provider, read that
/// family and nothing else: the other family is absent from listing and
/// refused on a direct read. A renewed login reads from memory once warm.
/// Once Alice changes her password, the saved login no longer renews.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_family_bound_viewer_reads_only_that_family() {
    use wyrd_ai::cards::{CardKind, CardSelector, ListCardsRequest};
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::ids::CardName;
    use wyrd_testing::human_login::FIXTURE_TENANT_SLUG;

    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    declare(&cards, "cards/repository_declaration/code-review.yaml").await;
    declare(&cards, "cards/repository_declaration/unrelated.yaml").await;
    let payments = CardName::new("code-review").expect("valid name");
    let other = CardName::new("unrelated-check").expect("valid name");
    let admin = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let password = "alice payments password";
    admin
        .create_user(&CreateUserRequest {
            username: "alice".to_owned(),
            password: SecretBearer::new(password.to_owned()),
            assignments: vec![ScopedRoleAssignment {
                role: "viewer".to_owned(),
                scope: PermissionScope::Card(CardPermissionScope::family(
                    CardKind::Verifier,
                    payments.clone(),
                )),
            }],
        })
        .await
        .expect("an administrator creates Alice");
    let alice = signed_in(&deployment, "alice", password).await;
    let own = Cards::connect_with(&alice.client)
        .await
        .expect("Alice connects with her saved login");

    let listed = own
        .list(ListCardsRequest {
            kind: Some(CardKind::Verifier),
            name: None,
            version_range: None,
            status: None,
            filter: None,
            include_prerelease: false,
            limit: None,
            cursor: None,
            order: None,
        })
        .await
        .expect("Alice lists Verifiers");
    let names: Vec<&str> = listed.items.iter().map(|card| card.name.as_str()).collect();
    assert_eq!(names, ["code-review"]);
    own.get(CardSelector::Named {
        kind: CardKind::Verifier,
        name: payments,
        version: None,
    })
    .await
    .expect("Alice reads the payments family");
    let refused = own
        .get(CardSelector::Named {
            kind: CardKind::Verifier,
            name: other,
            version: None,
        })
        .await
        .expect_err("the other family is hidden");
    assert_eq!(refused.code(), "WYRD_REGISTRY_404_CARD_NOT_FOUND");

    // A renewed login's token names its consumed refresh row, which is no
    // stored key; after the first request settles that, the rest of its
    // issuance second is served from memory without recompiling authority.
    alice
        .sso
        .expire_saved(alice.config.path(), FIXTURE_TENANT_SLUG);
    let renewed = Cards::connect_with(&saved_client(&deployment, alice.config.path()))
        .await
        .expect("the saved login renews");
    let read = || {
        renewed.get(CardSelector::Named {
            kind: CardKind::Verifier,
            name: CardName::new("code-review").expect("valid name"),
            version: None,
        })
    };
    read().await.expect("the renewed login reads");
    let authority = &deployment.server().state().auth.authority;
    let compiled = authority.compiles();
    for _ in 0..20 {
        read().await.expect("the renewed login reads");
    }
    assert_eq!(
        authority.compiles(),
        compiled,
        "warm requests of a renewed login never recompile authority"
    );

    // A changed password ends the saved login at its next renewal.
    alice
        .sso
        .change_local_password(
            FIXTURE_TENANT_SLUG,
            "alice",
            password,
            "alice changed password",
        )
        .await;
    alice
        .sso
        .expire_saved(alice.config.path(), FIXTURE_TENANT_SLUG);
    let Err(stale) = Cards::connect_with(&saved_client(&deployment, alice.config.path())).await
    else {
        panic!("the saved login no longer renews");
    };
    assert_eq!(
        (stale.code(), stale.problem().details["reason"].as_str()),
        (
            "WYRD_CLIENT_401_SAVED_LOGIN_UNUSABLE",
            Some("refresh_refused")
        ),
        "{stale}"
    );
    deployment.shutdown().await;
}

/// One retained verification row's trusted parent family.
#[derive(Debug, Deserialize)]
struct Parent {
    /// The verified Card's name.
    subject_name: String,
}

/// Viewer bound at the `support-reply` Service family, beside the grants of
/// execution records, lets a local User query, through raw SQL, only the
/// verification records retained under that family. The administrator sees both Services that share the
/// `no-refund-promise` Verifier. Alice's scans, joins, filters naming the
/// other family, and counts all see only her family's rows. A table she holds
/// no grant for is refused.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_family_bound_viewer_queries_only_that_familys_records() {
    use wyrd_ai::cards::CardKind;
    use wyrd_ai::state::DeclareOptions;
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::ids::CardName;
    use wyrd_testing::verification::{ExecutionGrant, execution_read};

    let deployment =
        Deployment::start_with(WyrdTestServer::builder().with_verification_runtime_for_test())
            .await;
    for path in [
        fixture("../examples/setup-check/support-reply.yaml"),
        fixture("cards/scoped_peer_reads/other-reply.yaml"),
    ] {
        let state = WyrdState::declare_with(
            &path,
            DeclareOptions {
                client: Some(deployment.admin()),
                ..DeclareOptions::default()
            },
        )
        .await
        .expect("the Service declares");
        state
            .run()
            .observe()
            .verify(
                "no-refund-promise",
                json!("Your refund request is approved."),
            )
            .await
            .expect("the reply is judged");
    }
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");

    // Execution SQL shows a family's records only beside a grant of each kind.
    let tenant = deployment.server().data_tenant_id();
    deployment
        .server()
        .seed_role(
            "execution_records",
            &[json!({"resource": "bifrost_query", "action": "read", "scope": "all"})],
        )
        .await
        .expect("role seeds");
    let records = ExecutionGrant::ALL.map(|kind| ScopedRoleAssignment {
        role: "execution_records".to_owned(),
        scope: execution_read(tenant, kind).scope,
    });
    let password = "alice payments password";
    Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects")
        .create_user(&CreateUserRequest {
            username: "alice".to_owned(),
            password: SecretBearer::new(password.to_owned()),
            assignments: std::iter::once(ScopedRoleAssignment {
                role: "viewer".to_owned(),
                scope: PermissionScope::Card(CardPermissionScope::family(
                    CardKind::Service,
                    CardName::new("support-reply").expect("valid name"),
                )),
            })
            .chain(records)
            .collect(),
        })
        .await
        .expect("an administrator creates Alice");
    let alice = signed_in(&deployment, "alice", password).await;
    let admin = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("the administrator connects");
    let own = Bifrost::connect_with(&alice.client, BifrostOptions::default())
        .await
        .expect("Alice connects with her saved login");
    let families = async |bifrost: &Bifrost, sql: &str| {
        let rows: Vec<Parent> = bifrost
            .sql_as(sql, &[])
            .await
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        rows.into_iter()
            .map(|row| row.subject_name)
            .collect::<BTreeSet<_>>()
    };
    let results = "SELECT subject_name FROM bifrost.verification.executions";
    assert_eq!(
        families(&admin, results).await,
        BTreeSet::from(["other-reply".to_owned(), "support-reply".to_owned()])
    );
    for sql in [
        results,
        "SELECT subject_name FROM bifrost.verification.execution_history",
        "SELECT r.subject_name FROM bifrost.verification.executions r \
         JOIN bifrost.verification.execution_history i ON r.execution_id = i.execution_id",
    ] {
        assert_eq!(
            families(&own, sql).await,
            BTreeSet::from(["support-reply".to_owned()]),
            "{sql}"
        );
    }
    assert!(
        families(
            &own,
            "SELECT subject_name FROM bifrost.verification.executions \
             WHERE subject_name = 'other-reply'"
        )
        .await
        .is_empty()
    );
    let count = async |bifrost: &Bifrost| {
        let rows: Vec<Count> = bifrost
            .sql_as(
                "SELECT COUNT(*) AS n FROM bifrost.verification.executions \
                 WHERE subject_name = 'support-reply'",
                &[],
            )
            .await
            .expect("results count");
        rows[0].n
    };
    let total: Vec<Count> = own
        .sql_as(
            "SELECT COUNT(*) AS n FROM bifrost.verification.executions",
            &[],
        )
        .await
        .expect("Alice counts results");
    assert_eq!(total[0].n, count(&admin).await);
    assert_eq!(count(&own).await, count(&admin).await);
    let refused = own
        .sql(TENANT_WIDE, &[])
        .await
        .expect_err("a table without a grant is refused");
    assert_eq!(
        WyrdError::from(refused).code(),
        "WYRD_VALA_403_QUERY_FORBIDDEN"
    );
    deployment.shutdown().await;
}

/// A group binding, a custom role and an exact-version binding each bound a
/// signed-in User's Card reads alike. Carol reads the `code-review` family
/// through a group holding viewer there, and loses it at her next request
/// once removed from the group. Dave holds a custom Card-reading role at
/// version 1.0.0 only, so he reads that version and not 2.0.0, published
/// after the grant. Neither reads the unrelated family.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn group_custom_and_exact_version_bindings_scope_reads() {
    use wyrd_ai::auth::{CreateGroupRequest, Operation, PutRoleRequest};
    use wyrd_ai::cards::{CardKind, CardSelector, ListCardsRequest};
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::ids::CardName;

    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let first = declare(&cards, "cards/repository_declaration/code-review.yaml").await;
    declare(&cards, "cards/repository_declaration/unrelated.yaml").await;
    let family = CardName::new("code-review").expect("valid name");
    let version_one = crate::support::declared(&first, "code-review");
    let uid_one = version_one
        .uid
        .clone()
        .expect("the server resolves the UID");
    let admin = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    // Every User is created with one grant at a family no Card belongs to.
    let elsewhere = || ScopedRoleAssignment {
        role: "viewer".to_owned(),
        scope: PermissionScope::Card(CardPermissionScope::family(
            CardKind::Verifier,
            CardName::new("no-such-family").expect("valid name"),
        )),
    };
    let user = async |name: &str| {
        let password = format!("{name} long password");
        let created = admin
            .create_user(&CreateUserRequest {
                username: name.to_owned(),
                password: SecretBearer::new(password.clone()),
                assignments: vec![elsewhere()],
            })
            .await
            .unwrap_or_else(|error| panic!("{name} is created: {error}"));
        (
            created.principal_id,
            signed_in(&deployment, name, &password).await,
        )
    };
    let verifiers = async |signed: &SignedIn| {
        Cards::connect_with(&signed.client)
            .await
            .expect("the saved login connects")
            .list(ListCardsRequest {
                kind: Some(CardKind::Verifier),
                name: None,
                version_range: None,
                status: None,
                filter: None,
                include_prerelease: false,
                limit: None,
                cursor: None,
                order: None,
            })
            .await
            .expect("Verifiers list")
            .items
            .into_iter()
            .map(|card| card.name.as_str().to_owned())
            .collect::<Vec<_>>()
    };

    // Carol reads the family through her group, and not after leaving it.
    let (carol_id, carol) = user("carol").await;
    let group = admin
        .create_group(&CreateGroupRequest {
            name: "payments-readers".to_owned(),
        })
        .await
        .expect("the group is created");
    admin
        .add_group_member(&group.id, &carol_id)
        .await
        .expect("Carol joins the group");
    admin
        .bind(&CreateRoleBindingRequest {
            subject: BindingSubject::Group { id: group.id },
            role: "viewer".to_owned(),
            scope: PermissionScope::Card(CardPermissionScope::family(
                CardKind::Verifier,
                family.clone(),
            )),
        })
        .await
        .expect("the group is bound");
    assert_eq!(verifiers(&carol).await, ["code-review"]);
    let held = admin
        .access(&carol_id, &AccessQuery::default())
        .await
        .expect("access reads");
    assert!(
        held.grants
            .iter()
            .any(|grant| matches!(&grant.source, GrantSource::Group { name, .. } if name == "payments-readers")),
        "{held:?}"
    );
    admin
        .remove_group_member(&group.id, &carol_id)
        .await
        .expect("Carol leaves the group");
    assert!(verifiers(&carol).await.is_empty());

    // Dave's custom role at version 1.0.0 reaches neither 2.0.0 nor the
    // unrelated family.
    let (dave_id, dave) = user("dave").await;
    admin
        .put_role(
            "payments_reader",
            &PutRoleRequest {
                operations: vec![
                    serde_json::from_value::<Operation>(
                        json!({"resource": "cards", "action": "read"}),
                    )
                    .expect("operation parses"),
                ],
                description: None,
            },
        )
        .await
        .expect("the custom role is stored");
    admin
        .bind(&CreateRoleBindingRequest {
            subject: BindingSubject::Principal {
                id: dave_id,
                kind: PrincipalKindTag::User,
            },
            role: "payments_reader".to_owned(),
            scope: PermissionScope::Card(CardPermissionScope::version(
                CardKind::Verifier,
                family.clone(),
                uid_one.clone(),
            )),
        })
        .await
        .expect("Dave is bound at version 1.0.0");
    let second = cards
        .declare_from_path(fixture("cards/repository_declaration/code-review-2.yaml"))
        .await
        .expect("version 2.0.0 registers");
    let version_two = crate::support::declared(&second, "code-review");
    let own = Cards::connect_with(&dave.client)
        .await
        .expect("Dave connects");
    own.get(CardSelector::Exact(version_one.clone()))
        .await
        .expect("Dave reads version 1.0.0");
    // Every read that finds no Card visible to its reader answers alike: a
    // hidden version or family, a name or UID no Card has, a visible Card's
    // UID under another kind, and another tenant's administrator asking for
    // this tenant's Card. Nothing in the answer tells a hidden Card from an
    // absent one.
    let uid_two = version_two
        .uid
        .clone()
        .expect("the server resolves the UID");
    let named = |name: &str| CardSelector::Named {
        kind: CardKind::Verifier,
        name: CardName::new(name).expect("valid name"),
        version: None,
    };
    let absent = wyrd_ai::cards::CardRef {
        name: CardName::new("no-such-check").expect("valid name"),
        uid: None,
        ..version_one.clone()
    };
    let no_uid = wyrd_spec::ids::CardUid::new("0190aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee".to_owned())
        .expect("a UUIDv7 is a valid Card UID");
    let outsider =
        Cards::connect_with(&deployment.client(&deployment.other_tenant_admin("elsewhere").await))
            .await
            .expect("the other tenant's administrator connects");
    let mut answers = BTreeSet::new();
    for (reader, selector) in [
        (&own, CardSelector::Exact(version_two)),
        (&own, named("unrelated-check")),
        (&own, CardSelector::uid(CardKind::Verifier, uid_two)),
        (&own, CardSelector::Exact(absent)),
        (&own, named("no-such-check")),
        (&own, CardSelector::uid(CardKind::Verifier, no_uid)),
        (&own, CardSelector::uid(CardKind::Model, uid_one.clone())),
        (&outsider, CardSelector::Exact(version_one)),
        (&outsider, CardSelector::uid(CardKind::Verifier, uid_one)),
    ] {
        let refused = reader.get(selector).await.expect_err("no Card is visible");
        assert_eq!(refused.code(), "WYRD_REGISTRY_404_CARD_NOT_FOUND");
        answers.insert(refused.to_string());
    }
    assert_eq!(
        answers.len(),
        1,
        "every refusal reads the same: {answers:?}"
    );
    deployment.shutdown().await;
}

/// The Card inventory counts and lists exactly the versions each reader's
/// grants reach. A `code-review` family reader counts both of its releases,
/// newest first; an exact-version reader counts 1.0.0 alone; the tenant
/// administrator counts what its own listing returns and lists the three
/// newest first among later registrations. A key without Card
/// read is refused rather than shown zero, and another tenant's
/// administrator sees none of these Cards.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn the_card_inventory_counts_only_readable_versions() {
    use wyrd_ai::cards::{CardKind, CardKindCount, ListCardsRequest};

    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let first = declare(&cards, "cards/repository_declaration/code-review.yaml").await;
    let unrelated = declare(&cards, "cards/repository_declaration/unrelated.yaml").await;
    let second = declare(&cards, "cards/repository_declaration/code-review-2.yaml").await;
    let uid = |receipt: &wyrd_ai::cards::DeclarationReceipt, name: &str| {
        crate::support::declared(receipt, name)
            .uid
            .expect("the server resolves the UID")
    };
    let (one, two, other) = (
        uid(&first, "code-review"),
        uid(&second, "code-review"),
        uid(&unrelated, "unrelated-check"),
    );
    let inventory = async |key: &str| {
        Cards::connect_with(&deployment.client(key))
            .await
            .expect("the key connects")
            .inventory()
            .await
    };
    let read = |scope: serde_json::Value| json!({"resource": "cards", "action": "read", "scope": {"card": scope}});
    let verifiers = |count| {
        vec![CardKindCount {
            kind: CardKind::Verifier,
            count,
        }]
    };

    let family = deployment
        .granted_key(
            "inventory_family",
            &[read(
                json!({"family": {"kind": "Verifier", "name": "code-review"}}),
            )],
        )
        .await;
    let family = inventory(&family).await.expect("the family reader counts");
    assert_eq!(family.counts, verifiers(2));
    let recent: Vec<_> = family
        .recent
        .iter()
        .map(|card| card.card_uid.clone())
        .collect();
    assert_eq!(recent, [two.clone(), one.clone()]);

    let version = deployment
        .granted_key(
            "inventory_version",
            &[read(
                json!({"version": {"kind": "Verifier", "name": "code-review", "uid": one}}),
            )],
        )
        .await;
    let version = inventory(&version)
        .await
        .expect("the version reader counts");
    assert_eq!(version.counts, verifiers(1));
    let recent: Vec<_> = version
        .recent
        .iter()
        .map(|card| card.card_uid.clone())
        .collect();
    assert_eq!(recent, std::slice::from_ref(&one));

    let admin = cards.inventory().await.expect("the administrator counts");
    let listed = cards
        .list(ListCardsRequest {
            kind: Some(CardKind::Verifier),
            name: None,
            version_range: None,
            status: None,
            filter: None,
            include_prerelease: true,
            limit: Some(200),
            cursor: None,
            order: None,
        })
        .await
        .expect("the administrator lists Verifiers");
    let counted = admin
        .counts
        .iter()
        .find(|count| count.kind == CardKind::Verifier)
        .expect("Verifiers are counted");
    assert_eq!(
        usize::try_from(counted.count).ok(),
        Some(listed.items.len())
    );
    let ours = [two.clone(), other.clone(), one.clone()];
    let recent: Vec<_> = admin
        .recent
        .iter()
        .map(|card| card.card_uid.clone())
        .filter(|uid| ours.contains(uid))
        .collect();
    assert_eq!(recent, ours, "newest first among the newest registrations");

    let none = deployment
        .scoped_key("inventory_no_cards", &["executions:read"])
        .await;
    let refused = inventory(&none).await.expect_err("no Card read is refused");
    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    let outsider = inventory(&deployment.other_tenant_admin("inventory-elsewhere").await)
        .await
        .expect("the other tenant counts its own Cards");
    assert!(
        outsider
            .counts
            .iter()
            .all(|count| count.kind != CardKind::Verifier),
        "{outsider:?}"
    );
    assert!(
        !outsider
            .recent
            .iter()
            .any(|card| ours.contains(&card.card_uid)),
        "{outsider:?}"
    );
    deployment.shutdown().await;
}

/// One Card lookup returns every named Card the reader may see, once, in
/// kind, name and version order. A `code-review` family reader naming both
/// releases, an unrelated Verifier and a missing version gets the two
/// releases alone; the administrator gets the unrelated Verifier by UID with
/// its stored spec, and no longer after deleting it. A Prompt reader never
/// learns the Agent that references the Prompt, through inbound refs, by UID
/// or as a related Card; an exact-version Prompt reader who may read that
/// Agent family, and the administrator, see it. A key without Card read is
/// refused, and more than 1000 refs and UIDs are refused before any read.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn the_card_lookup_returns_only_live_readable_cards() {
    use wyrd_ai::cards::{
        CardKind, CardLookupRequest, CardSelector, RelatedCardsRequest, RelatedCardsResponse,
        RelatedDirection,
    };

    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let first = declare(&cards, "cards/repository_declaration/code-review.yaml").await;
    let second = declare(&cards, "cards/repository_declaration/code-review-2.yaml").await;
    let unrelated = declare(&cards, "cards/repository_declaration/unrelated.yaml").await;
    let one = crate::support::declared(&first, "code-review");
    let two = crate::support::declared(&second, "code-review");
    let other = crate::support::declared(&unrelated, "unrelated-check");
    let missing = wyrd_ai::cards::CardRef {
        version: "9.9.9".parse().expect("the version parses"),
        uid: None,
        ..one.clone()
    };
    let request = CardLookupRequest {
        refs: vec![two.clone(), other.clone(), one.clone(), missing],
        uids: Vec::new(),
        include_spec: false,
        include_inbound: true,
    };
    let names = |response: &wyrd_ai::cards::CardLookupResponse| -> Vec<String> {
        response
            .items
            .iter()
            .map(|item| format!("{}@{}", item.card.name, item.card.version))
            .collect()
    };

    let family = deployment
        .granted_key(
            "lookup_family",
            &[json!({"resource": "cards", "action": "read", "scope": {"card": {"family": {"kind": "Verifier", "name": "code-review"}}}})],
        )
        .await;
    let family = Cards::connect_with(&deployment.client(&family))
        .await
        .expect("the key connects");
    let found = family
        .lookup(&request)
        .await
        .expect("the family reader looks up");
    assert_eq!(names(&found), ["code-review@1.0.0", "code-review@2.0.0"]);
    assert!(found.items.iter().all(|item| item.spec.is_none()));
    assert!(
        found
            .items
            .iter()
            .all(|item| item.inbound_refs.as_ref().is_some_and(Vec::is_empty)),
        "{found:?}"
    );

    let by_uid = CardLookupRequest {
        refs: Vec::new(),
        uids: vec![other.uid.clone().expect("the server resolves the UID")],
        include_spec: true,
        include_inbound: false,
    };
    let admin = cards
        .lookup(&by_uid)
        .await
        .expect("the administrator looks up");
    assert_eq!(names(&admin), ["unrelated-check@1.0.0"]);
    let spec = admin.items[0].spec.as_ref().expect("the spec is included");
    assert_eq!(
        spec["description"],
        "Lives beside wyrd.toml but no Repository selects it."
    );
    cards
        .delete(CardSelector::exact(other.clone()))
        .await
        .expect("the administrator deletes the unrelated Verifier");
    let after = cards
        .lookup(&by_uid)
        .await
        .expect("the lookup still answers");
    assert!(
        after.items.is_empty(),
        "a deleted Card is omitted: {after:?}"
    );
    let all = cards
        .lookup(&request)
        .await
        .expect("the administrator looks up refs");
    assert_eq!(names(&all), ["code-review@1.0.0", "code-review@2.0.0"]);

    // A readable Prompt referenced by an Agent its reader may not read.
    let prompt = crate::support::declared(
        &declare(&cards, "cards/ui_cards/support-reply-1.1.0.yaml").await,
        "support-reply",
    );
    let agent = crate::support::declared(
        &declare(&cards, "cards/ui_cards/reply-agent.yaml").await,
        "reply-agent",
    );
    let referred = CardLookupRequest {
        refs: vec![prompt.clone()],
        uids: vec![agent.uid.clone().expect("the server resolves the UID")],
        include_spec: false,
        include_inbound: true,
    };
    let users = RelatedCardsRequest {
        card_ref: prompt.clone(),
        direction: RelatedDirection::Inbound,
        kinds: Vec::new(),
        include_spec: false,
        include_inbound: false,
        cursor: None,
    };
    let uses = RelatedCardsRequest {
        card_ref: agent.clone(),
        direction: RelatedDirection::Outbound,
        kinds: vec![CardKind::Prompt],
        include_spec: true,
        ..users.clone()
    };
    let related = |response: &RelatedCardsResponse| -> Vec<String> {
        response
            .items
            .iter()
            .map(|item| format!("{}@{}", item.card.name, item.card.version))
            .collect()
    };
    let prompt_reader = deployment
        .granted_key(
            "lookup_prompt_family",
            &[json!({"resource": "cards", "action": "read", "scope": {"card": {"family": {"kind": "Prompt", "name": "support-reply"}}}})],
        )
        .await;
    let prompt_reader = Cards::connect_with(&deployment.client(&prompt_reader))
        .await
        .expect("the key connects");
    let seen = prompt_reader
        .lookup(&referred)
        .await
        .expect("the Prompt reader looks up");
    assert_eq!(names(&seen), ["support-reply@1.1.0"]);
    assert_eq!(seen.items[0].inbound_refs, Some(Vec::new()), "{seen:?}");
    assert!(!seen.items[0].more_inbound);
    let page = prompt_reader
        .related(&users)
        .await
        .expect("the Prompt reader reads related Cards");
    assert!(
        page.items.is_empty() && page.next_cursor.is_none(),
        "{page:?}"
    );
    let page = prompt_reader
        .related(&uses)
        .await
        .expect("a hidden root relates to nothing");
    assert!(page.items.is_empty(), "{page:?}");

    let exact = deployment
        .granted_key(
            "lookup_prompt_version",
            &[
                json!({"resource": "cards", "action": "read", "scope": {"card": {"version": {"kind": "Prompt", "name": "support-reply", "uid": prompt.uid}}}}),
                json!({"resource": "cards", "action": "read", "scope": {"card": {"family": {"kind": "Agent", "name": "reply-agent"}}}}),
            ],
        )
        .await;
    let exact = Cards::connect_with(&deployment.client(&exact))
        .await
        .expect("the key connects");
    let seen = exact
        .lookup(&referred)
        .await
        .expect("the exact reader looks up");
    assert_eq!(names(&seen), ["reply-agent@1.0.0", "support-reply@1.1.0"]);
    let sources = seen.items[1].inbound_refs.clone().unwrap_or_default();
    assert_eq!(
        sources
            .iter()
            .map(|source| source.uid.clone())
            .collect::<Vec<_>>(),
        std::slice::from_ref(&agent.uid)
    );
    let page = exact
        .related(&users)
        .await
        .expect("the exact reader reads related Cards");
    assert_eq!(related(&page), ["reply-agent@1.0.0"]);
    // A Card read names only what the Card references: the Agent names its
    // Prompt, and the Prompt's read never lists the Agent paged above.
    let read = exact
        .get(CardSelector::Exact(prompt.clone()))
        .await
        .expect("the exact reader reads the Prompt");
    assert!(read.relationships.outbound_refs.is_empty(), "{read:?}");
    let read = exact
        .get(CardSelector::Exact(agent.clone()))
        .await
        .expect("the exact reader reads the Agent");
    let referenced: Vec<&str> = read
        .relationships
        .outbound_refs
        .iter()
        .map(|edge| edge.card_ref.name.as_str())
        .collect();
    assert_eq!(referenced, ["support-reply"]);

    let page = cards
        .related(&uses)
        .await
        .expect("the administrator reads the Agent's Prompt");
    assert_eq!(related(&page), ["support-reply@1.1.0"]);
    assert!(page.items[0].spec.is_some() && page.next_cursor.is_none());

    let none = deployment
        .scoped_key("lookup_no_cards", &["executions:read"])
        .await;
    let none = Cards::connect_with(&deployment.client(&none))
        .await
        .expect("the key connects");
    let refused = none
        .lookup(&request)
        .await
        .expect_err("no Card read is refused");
    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    let refused = none
        .related(&users)
        .await
        .expect_err("no Card read is refused a related read");
    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    let over = CardLookupRequest {
        refs: vec![one.clone(); 1001],
        ..CardLookupRequest::default()
    };
    let refused = cards
        .lookup(&over)
        .await
        .expect_err("1001 entries are refused");
    assert_eq!(refused.code(), "WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE");
    deployment.shutdown().await;
}

/// Family and exact-version editors author, upload and delete only the Cards
/// their grants cover.
///
/// An editor of the `support-model` family declares a release whose file
/// uploads and completes, and deletes a later release by UID; a Prompt
/// declaration, a Prompt delete and a desk graph that also carries
/// uncovered Agent and Verifier members are refused, and the
/// refused graph persists no member. An editor of exactly 1.0.0 deletes it
/// by reference and is refused the Prompt.
///
/// # Panics
/// Panics when a step fails or an outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn scoped_editors_change_only_the_cards_they_cover() {
    use wyrd_ai::cards::{CardKind, CardSelector, ListCardsRequest};
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::ids::CardName;

    let deployment = Deployment::start().await;
    let admin = Principals::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let editor_at = async |name: &str, scopes: Vec<CardPermissionScope>| {
        let created = admin
            .create_service_principal(&CreateServicePrincipalRequest {
                name: name.to_owned(),
                assignments: scopes
                    .into_iter()
                    .map(|scope| ScopedRoleAssignment {
                        role: "editor".to_owned(),
                        scope: PermissionScope::Card(scope),
                    })
                    .collect(),
                description: None,
                workload_restriction: None,
            })
            .await
            .unwrap_or_else(|error| panic!("{name} is created: {error}"));
        Cards::connect_with(&deployment.client(created.credential.expose()))
            .await
            .expect("handle connects")
    };
    let model = CardName::new("support-model").expect("valid name");
    let family = editor_at(
        "model-editor",
        vec![
            CardPermissionScope::family(CardKind::Model, model.clone()),
            CardPermissionScope::family(
                CardKind::Service,
                CardName::new("support-desk").expect("valid name"),
            ),
        ],
    )
    .await;
    let denied = |error: WyrdError| assert_eq!(error.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    let first = family
        .declare_from_path(&fixture("cards/declare_and_pull/support-model.yaml"))
        .await
        .expect("the family editor declares its release and uploads its file");
    assert!(first.outcomes[0].artifact_hash.is_some());
    let first = crate::support::declared(&first, "support-model");

    denied(
        family
            .declare_from_path(&fixture(AUTHORED))
            .await
            .expect_err("another family is refused"),
    );
    let cards = deployment.cards().await;
    let prompt = declare(&cards, AUTHORED).await.root;
    denied(
        family
            .delete(CardSelector::Exact(prompt.clone()))
            .await
            .expect_err("another family's delete is refused"),
    );
    denied(
        family
            .declare_from_path(&fixture("cards/declare_and_pull/support-desk.yaml"))
            .await
            .expect_err("a graph with uncovered members is refused"),
    );
    let services = cards
        .list(ListCardsRequest {
            kind: None,
            name: None,
            version_range: None,
            status: None,
            filter: None,
            include_prerelease: false,
            limit: None,
            cursor: None,
            order: None,
        })
        .await
        .expect("Cards list");
    let names: BTreeSet<&str> = services
        .items
        .iter()
        .map(|card| card.name.as_str())
        .collect();
    for member in ["support-desk", "support-agent", "no-refund-promise"] {
        assert!(!names.contains(member), "{member} persisted: {names:?}");
    }

    let second = family
        .declare_from_path(fixture("cards/declare_and_pull/support-model-2.yaml"))
        .await
        .expect("the family editor declares a later release");
    let second = crate::support::declared(&second, "support-model");
    family
        .delete(CardSelector::Uid {
            kind: CardKind::Model,
            name: None,
            version: None,
            uid: second.uid.clone().expect("the server resolves the UID"),
        })
        .await
        .expect("the family editor deletes its release by UID");

    let exact = editor_at(
        "release-editor",
        vec![CardPermissionScope::version(
            CardKind::Model,
            model,
            first.uid.clone().expect("the server resolves the UID"),
        )],
    )
    .await;
    denied(
        exact
            .delete(CardSelector::Exact(prompt))
            .await
            .expect_err("the exact editor cannot delete the Prompt"),
    );
    exact
        .delete(CardSelector::Exact(first))
        .await
        .expect("the exact editor deletes its version by reference");
    deployment.shutdown().await;
}
