from typing import Literal, TypeAlias, TypedDict

from ..client import WyrdClient

GithubConnectionState: TypeAlias = Literal["not_connected", "active", "suspended"]
"""A tenant connection's state; ``suspended`` follows GitHub's suspension."""

class GithubConnectResponse(TypedDict):
    """The receipt of a begun connection.

    ``authorization_url`` is GitHub's install URL, which completes only in a
    browser signed in to Wyrd as the same principal; ``expires_at`` is the
    RFC 3339 UTC time the transaction expires.
    """

    authorization_url: str
    expires_at: str

class GithubAppIdentity(TypedDict):
    """The deployment's configured GitHub App."""

    id: int
    slug: str

class GithubRepositoryAccess(TypedDict):
    """One repository the installation and the authorizing user can both reach."""

    repository_id: str
    full_name: str

class GithubConnectionView(TypedDict):
    """A tenant's redacted GitHub connection; no token, code, or key is returned.

    ``installation_id``, ``connected_at``, and ``updated_at`` are ``None``
    while ``state`` is ``not_connected``; timestamps are RFC 3339 UTC strings.
    """

    host: str
    app: GithubAppIdentity
    state: GithubConnectionState
    installation_id: int | None
    repositories: list[GithubRepositoryAccess]
    connected_at: str | None
    updated_at: str | None

class GithubPullRequestReviewResponse(TypedDict):
    """An accepted pull request review: its generation and every member.

    ``executions`` lists every member execution ID in binding order,
    refused members included, as the generation's ``frozen_members`` in
    ``bifrost.github.pull_request_reviews`` records it.
    """

    generation: str
    executions: list[str]

class GithubConnection:
    """Tenant-scoped GitHub connection handle.

    Every call blocks with the GIL released until the server answers. The
    read needs ``github_connections:read`` and connect and disconnect
    ``github_connections:write``; a review request
    needs ``cards:read`` and ``verifier:read`` and ``verifier:run`` on every
    selected Verifier. No call ever returns a GitHub token, code, or key.
    """

    def __init__(self, client: WyrdClient | None = None) -> None:
        """Build a handle; no IO or credential resolution happens here.

        The first server operation connects exactly as ``connect`` does, once
        per handle, and raises its errors.

        Args:
            client: the ``WyrdClient`` to act as, sharing its transport and
                token cache. Omitted, the ambient client resolves from
                ``[client]`` in the Wyrd ``config.toml``, then the
                environment, then the saved ``wyrd auth login``.

        """
        ...
    @staticmethod
    def connect(client: WyrdClient | None = None) -> GithubConnection:
        """Build a handle and connect it now.

        Args:
            client: the ``WyrdClient`` to act as. Omitted, the ambient client
                resolves as for the constructor.

        Raises:
            WyrdError: ``WYRD_CLIENT_401_NO_CREDENTIALS`` when no credential
                resolves; ``WYRD_CLIENT_400_CONFIG_INVALID`` for an unreadable
                ``config.toml``; the server's error for a refused credential
                exchange.

        """
        ...

    def begin(self) -> GithubConnectResponse:
        """Begin a connection and return GitHub's install URL.

        The tenant is connected only after that URL completes in a browser
        signed in to Wyrd as the same principal and GitHub confirms the
        installation and the authorizing user's access.

        Raises:
            WyrdError: ``WYRD_GITHUB_503_NOT_CONFIGURED`` when the deployment
                has no GitHub App; ``WYRD_PERMISSION_403_DENIED_RBAC`` without
                ``github_connections:write``.

        """
        ...

    def get(self) -> GithubConnectionView:
        """Read the caller tenant's connection.

        Raises:
            WyrdError: ``WYRD_GITHUB_503_NOT_CONFIGURED`` when the deployment
                has no GitHub App; ``WYRD_PERMISSION_403_DENIED_RBAC`` without
                ``github_connections:read``.

        """
        ...

    def disconnect(self) -> GithubConnectionView:
        """Release the caller tenant's installation and return the ``not_connected`` view.

        Raises:
            WyrdError: ``WYRD_GITHUB_503_NOT_CONFIGURED`` when the deployment
                has no GitHub App; ``WYRD_PERMISSION_403_DENIED_RBAC`` without
                ``github_connections:write``; ``WYRD_GITHUB_404_NOT_CONNECTED``
                when nothing is connected.

        """
        ...

    def review_pull_request(
        self, *, host: str, repository_id: str, number: int, idempotency_key: str
    ) -> GithubPullRequestReviewResponse:
        """Request a fresh review of one connected pull request.

        The selected Repository's whole ``pull_request`` binding set reviews
        the pull request's current source, even at an unchanged head, and
        supersedes the older generation. Members run under the Repository
        declaration's authority.

        Args:
            host: the connection's GitHub host, as ``get()["host"]`` reports it.
            repository_id: GitHub's numeric id of the base repository.
            number: the pull request number.
            idempotency_key: names the request; a retry with the same key
                for the same pull request returns the same generation and
                members, and a new key admits a new generation.

        Raises:
            WyrdError: ``WYRD_PERMISSION_403_DENIED_RBAC`` without the
                permissions above; ``WYRD_GITHUB_409_PULL_REQUEST_NOT_REVIEWABLE``
                with ``details["reason"]`` ``not_found``, ``closed``, ``draft``
                or ``no_bindings``, accepting nothing;
                ``WYRD_GITHUB_503_PROVIDER_UNAVAILABLE`` when GitHub cannot
                answer, retryable under the same key.

        """
        ...

__all__ = ["GithubConnection"]
