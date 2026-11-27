"""A tenant declares its connected repository's review policy from ``wyrd.toml`` or YAML.

Wyrd verifies the repository against the GitHub connection, registers only
the listed Verifiers, and selects the declared version only once the
declaration completes.
"""

import shutil
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest
from wyrd import WyrdError, verify
from wyrd.cards import CardKind, CardRef, Cards, RepositoryList
from wyrd.client import WyrdClient
from wyrd.github import GithubConnection
from wyrd.testing import GithubAppMock, GithubBrowser, WyrdTestServer, cli

from .support import FIXTURES, binding_ids, binding_status

pytestmark = pytest.mark.integration

STORY = FIXTURES / "cards/repository_declaration"


@pytest.fixture
def mock() -> GithubAppMock:
    """A GitHub where ``octo`` installs ``101`` with ``acme/api`` and ``acme/web``."""
    mock = GithubAppMock()
    mock.add_installation(101, [(1, "acme/api"), (2, "acme/web")])
    mock.add_user("octo", [101])
    mock.sign_in("octo")
    mock.install_target(101)
    return mock


@pytest.fixture
def server(mock: GithubAppMock) -> Iterator[WyrdTestServer]:
    """A deployment whose GitHub App is configured against ``mock``."""
    with WyrdTestServer(mutate_env=False, github=mock) as server:
        yield server


@pytest.fixture
def admin(server: WyrdTestServer) -> WyrdClient:
    """A tenant administrator who connected installation ``101``."""
    key = server.bootstrap_service(["admin"], name="repository-admin")
    admin = WyrdClient(server_url=server.base_url, credential=key, grpc_url=server.grpc_url)
    receipt = GithubConnection(admin).begin()
    browser = GithubBrowser.sign_in(server.base_url, server.tenant_slug, key)
    status, view, _ = browser.open(receipt["authorization_url"])
    assert status == 200, view
    return admin


def checkout(mock: GithubAppMock, full_name: str, destination: Path) -> Path:
    """A copy of the story fixtures whose origin is ``full_name`` on the mock's host."""
    shutil.copytree(STORY, destination)
    (destination / ".git").mkdir()
    (destination / ".git/config").write_text(
        f'[remote "origin"]\n\turl = http://{mock.host}/{full_name}.git\n'
    )
    return destination


def policy(root: Path, variant: str) -> Path:
    """Make ``policies/<variant>.toml`` the checkout's ``wyrd.toml`` and return its path."""
    toml = root / "wyrd.toml"
    shutil.copyfile(root / "policies" / f"{variant}.toml", toml)
    return toml


def repository(cards: Cards, ref: CardRef) -> tuple[dict, int]:
    """The served Repository selection and binding count of ``ref``."""
    status = cards.get(ref).status or {}
    return status["repository"], len((status.get("verification") or {}).get("binding_ids", []))


def test_toml_policy_is_selected_only_once_declared(
    admin: WyrdClient, mock: GithubAppMock, tmp_path: Path
) -> None:
    cards = Cards(admin)
    cards.declare_from_path(FIXTURES / "cards/verify_in_real_time/answer-check.yaml")
    root = checkout(mock, "acme/api", tmp_path / "api")

    first = cards.declare_from_path(policy(root, "minimal"))
    assert first.root.kind == CardKind.Repository
    assert first.root.name == "api"
    assert [outcome.card_ref.name for outcome in first.outcomes] == ["code-review", "api"]
    status, bindings = repository(cards, first.root)
    assert status["selected"] is True
    assert status["selected_version"] == first.root.version
    assert status["full_name"] == "acme/api"
    assert bindings == 1
    assert cards.declare_from_path(policy(root, "minimal")).root == first.root

    changed = cards.declare_from_path(policy(root, "changed"))
    assert changed.root.version != first.root.version
    assert repository(cards, changed.root) == (
        {
            "selected": True,
            "selected_version": changed.root.version,
            "selected_bindings": 2,
            "full_name": "acme/api",
        },
        2,
    )
    replaced = repository(cards, first.root)[0]
    assert (replaced["selected"], replaced["selected_version"], replaced["selected_bindings"]) == (
        False,
        changed.root.version,
        2,
    )

    for variant, code in (
        ("pinned", "WYRD_REGISTRY_409_SPEC_DRIFT"),
        ("missing", "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY"),
    ):
        with pytest.raises(WyrdError) as refused:
            cards.declare_from_path(policy(root, variant))
        assert refused.value.code == code
    assert repository(cards, changed.root)[0]["selected"] is True

    assert cards.declare_from_path(policy(root, "rollback")).root == first.root
    assert repository(cards, first.root)[0]["selected"] is True

    empty = cards.declare_from_path(policy(root, "empty"))
    assert repository(cards, empty.root) == (
        {
            "selected": True,
            "selected_version": empty.root.version,
            "selected_bindings": 0,
            "full_name": "acme/api",
        },
        0,
    )
    assert GithubConnection(admin).get()["state"] == "active"


def test_yaml_repository_declares_through_the_same_lifecycle(admin: WyrdClient) -> None:
    cards = Cards(admin)
    receipt = cards.declare_from_path(STORY / "repository.yaml")
    assert receipt.root.kind == CardKind.Repository
    assert receipt.root.name == "web"
    status, bindings = repository(cards, receipt.root)
    assert (status["selected"], status["full_name"], bindings) == (True, "acme/web", 1)


def test_the_repository_listing_joins_selection_access_and_bindings(
    admin: WyrdClient, server: WyrdTestServer
) -> None:
    cards = Cards(admin)
    receipt = cards.declare_from_path(STORY / "repository.yaml")

    def rows(page: RepositoryList) -> list[tuple[str | None, str | None, str]]:
        return [(row.name, row.full_name, row.readiness) for row in page.items]

    listed = cards.repositories()
    web = ("web", "acme/web", "ready")
    api = (None, "acme/api", "undeclared")
    assert rows(listed) == [web, api]
    assert (listed.total, listed.undeclared_included, listed.next_cursor) == (2, True, None)
    entry = listed.items[0]
    assert (entry.selected_version, entry.versions, entry.bindings, entry.repository_id) == (
        str(receipt.root.version),
        1,
        1,
        "2",
    )

    first = cards.repositories(limit=1)
    rest = cards.repositories(limit=1, cursor=first.next_cursor)
    assert (rows(first), rows(rest), rest.total) == ([web], [api], 2)
    assert rows(cards.repositories(repository_id="2")) == [web]
    assert rows(cards.repositories(show="undeclared")) == [api]
    assert rows(cards.repositories(query="ACME/W")) == [web]

    reader = WyrdClient(
        server_url=server.base_url,
        credential=server.scoped_api_key("repositories_cards_only", ["cards:read"]),
        grpc_url=server.grpc_url,
    )
    hidden = Cards(reader).repositories()
    assert (rows(hidden), hidden.undeclared_included) == ([web], False)

    refusals: list[tuple[dict[str, Any], str]] = [
        ({"limit": 0}, "WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE"),
        ({"cursor": "not-a-cursor"}, "WYRD_REGISTRY_400_INVALID_CARD_SPEC"),
        ({"show": "everything"}, "WYRD_SPEC_400_VALIDATION"),
    ]
    for kwargs, code in refusals:
        with pytest.raises(WyrdError) as refused:
            cards.repositories(**kwargs)
        assert refused.value.code == code
    none = WyrdClient(
        server_url=server.base_url,
        credential=server.scoped_api_key("repositories_no_cards", ["executions:read"]),
        grpc_url=server.grpc_url,
    )
    with pytest.raises(WyrdError) as denied:
        Cards(none).repositories()
    assert denied.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"


def test_repository_identity_is_verified_by_the_connection(
    admin: WyrdClient, mock: GithubAppMock, tmp_path: Path
) -> None:
    cards = Cards(admin)
    with pytest.raises(WyrdError) as unselected:
        cards.declare_from_path(policy(checkout(mock, "acme/vault", tmp_path / "vault"), "minimal"))
    assert unselected.value.code == "WYRD_GITHUB_403_REPOSITORY_INACCESSIBLE"

    root = checkout(mock, "acme/api", tmp_path / "api")
    cards.declare_from_path(policy(root, "minimal"))
    with pytest.raises(WyrdError) as named:
        cards.declare_from_path(policy(root, "named"))
    assert named.value.code == "WYRD_REGISTRY_409_REPOSITORY_IDENTITY_CONFLICT"


def test_cli_checks_offline_and_declares_the_policy(
    admin: WyrdClient, mock: GithubAppMock, tmp_path: Path
) -> None:
    root = checkout(mock, "acme/api", tmp_path / "api")

    report = cli.declare_check(policy(root, "minimal"))
    assert [card.name for card in report.cards] == ["code-review", "api"]
    assert report.deferred == [
        "repository_identity",
        "registered_references",
        "authorization",
        "version_assignment",
    ]
    bare = tmp_path / "bare"
    shutil.copytree(STORY, bare)
    with pytest.raises(WyrdError) as missing:
        cli.declare_check(policy(bare, "minimal"))
    assert missing.value.code == "WYRD_LOADER_400_INVALID_ENVELOPE"
    assert missing.value.details["diagnostics"][0]["code"] == (
        "WYRD_REGISTRY_400_REPOSITORY_IDENTITY_MISSING"
    )
    with pytest.raises(WyrdError) as broken:
        cli.declare(policy(root, "broken"))
    assert broken.value.code == "WYRD_LOADER_400_INVALID_ENVELOPE"

    receipt = cli.declare(policy(root, "minimal"), client=admin)
    assert receipt.root.kind == CardKind.Repository
    assert repository(Cards(admin), receipt.root)[0]["selected"] is True


def test_pull_requests_admit_pinned_executions_and_supersede_them(
    admin: WyrdClient, mock: GithubAppMock, server: WyrdTestServer, tmp_path: Path
) -> None:
    cards = Cards(admin)
    receipt = cards.declare_from_path(
        policy(checkout(mock, "acme/api", tmp_path / "api"), "minimal")
    )
    [binding] = binding_ids(cards, receipt.root)

    def deliver(action: str) -> "verify.ExecutionState":
        payload = mock.pull_request_event(101, 1, 7, action)
        assert mock.deliver(server.base_url, "pull_request", payload) == 202
        newest = binding_status(server, binding)["last_execution_id"]
        return verify.Execution(newest, admin).status()

    mock.set_pull_request(1, 7, "b1", "a1")
    opened = deliver("opened")
    assert opened["status"] == "pending"
    pins = opened["pull_request"]
    assert (pins["number"], pins["repository_id"]) == (7, "1")
    assert pins["base"] == {"ref": "main", "sha": "b1"}
    assert pins["head"] == {"ref": "feature", "sha": "a1"}
    assert pins["head_repository_id"] == "1"
    assert pins["delivery_id"]

    mock.set_pull_request(1, 7, "b1", "b2")
    pushed = deliver("synchronize")
    assert pushed["execution_id"] != opened["execution_id"]
    superseded = verify.Execution(opened["execution_id"], admin).status()
    assert superseded["status"] == "cancelled"
    assert superseded["error"]["code"] == "pull_request_superseded"
    assert superseded["pull_request"]["head"]["sha"] == "a1"

    mock.set_pull_request(1, 7, "b1", "b2", open=False)
    payload = mock.pull_request_event(101, 1, 7, "closed")
    assert mock.deliver(server.base_url, "pull_request", payload) == 202
    closed = verify.Execution(pushed["execution_id"], admin).status()
    assert (closed["status"], closed["error"]["code"]) == ("cancelled", "pull_request_closed")


def test_a_review_request_admits_a_new_generation_and_replays_by_key(
    admin: WyrdClient, mock: GithubAppMock, tmp_path: Path
) -> None:
    Cards(admin).declare_from_path(policy(checkout(mock, "acme/api", tmp_path / "api"), "minimal"))
    github = GithubConnection(admin)
    mock.set_pull_request(1, 8, "b1", "a1")

    def review(key: str, number: int = 8) -> dict:
        return dict(
            github.review_pull_request(
                host=mock.host, repository_id="1", number=number, idempotency_key=key
            )
        )

    first = review("python-review-a")
    [member] = first["executions"]
    pins = verify.Execution(member, admin).status()["pull_request"]
    assert (pins["generation"], pins["members"], pins["request_key"]) == (
        first["generation"],
        [member],
        "python-review-a",
    )
    assert "delivery_id" not in pins
    assert review("python-review-a") == first

    second = review("python-review-b")
    assert second["generation"] != first["generation"]
    superseded = verify.Execution(member, admin).status()
    assert (superseded["status"], superseded["error"]["code"]) == (
        "cancelled",
        "pull_request_superseded",
    )
    assert review("python-review-a") == first

    mock.set_pull_request(1, 9, "b1", "a1", open=False)
    with pytest.raises(WyrdError) as closed:
        review("python-review-closed", number=9)
    assert closed.value.code == "WYRD_GITHUB_409_PULL_REQUEST_NOT_REVIEWABLE"
    assert closed.value.details["reason"] == "closed"
