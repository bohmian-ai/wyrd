from typing import Literal

from ._http_auth import HttpAuth

class WyrdClient:
    """Authenticated Wyrd client that can act for another principal.

    Construction resolves omitted values from the environment, then the saved
    ``wyrd auth login`` for this server (the newest unless ``WYRD_TENANT`` selects
    one), then ``~/.config/wyrd/credentials.toml``. The client's own
    credential is the actor in ``on_behalf_of``.
    """

    def __init__(
        self,
        server_url: str | None = None,
        credential: str | None = None,
        grpc_url: str | None = None,
        *,
        workload_uid: str | None = None,
    ) -> None:
        """Build a client, resolving every omitted value locally.

        Construction resolves the credential but makes no network call.

        Args:
            server_url: the HTTP server URL; a trailing ``/`` is dropped.
                Resolved from ``WYRD_SERVER_URL`` and then
                ``http://localhost:8080`` if omitted.
            credential: the client's own credential, in one of two forms.
                A Wyrd API key (``wyrd_sk_…``) is exchanged with the server
                for a short-lived access token on first use and renewed
                before expiry. Any other value is an access token and is
                presented as-is until it expires. Resolved through
                ``WYRD_ACCESS_TOKEN`` → ``WYRD_WORKLOAD_TOKEN`` + tenant →
                ``WYRD_API_KEY`` → this server's saved ``wyrd auth login`` →
                ``~/.config/wyrd/credentials.toml``
                ``[default].api_key`` if omitted.
            grpc_url: the gRPC endpoint. Resolved from the saved
                ``[client].grpc_url``, then ``WYRD_GRPC_URL`` if omitted;
                without either, an ``https`` server URL's own origin (443
                unless it names a port) or an ``http`` server URL's host on
                port ``50051``.
            workload_uid: the exact Service Card UID the client runs
                as, as ``for_workload`` selects it. Resolved from
                ``WYRD_WORKLOAD_UID`` if omitted; without either, work is
                rootless.

        Raises:
            WyrdError: ``WYRD_CLIENT_401_NO_CREDENTIALS`` when no credential
                resolves; ``WYRD_CLIENT_401_SAVED_LOGIN_UNUSABLE`` when this
                server has saved logins but none for ``WYRD_TENANT``, or the saved
                login can no longer be renewed; ``WYRD_SPEC_400_VALIDATION``
                when ``workload_uid`` is not a UUIDv7;
                ``WYRD_CLIENT_503_TRANSPORT_DOWN`` when the HTTP transport
                cannot be built.

        """
        ...

    @property
    def server_url(self) -> str:
        """The effective HTTP server URL this client sends requests to."""
        ...

    @property
    def grpc_url(self) -> str:
        """The effective gRPC endpoint, resolved as described in ``WyrdClient()``."""
        ...

    @property
    def workload_uid(self) -> str | None:
        """The exact Service Card UID this client runs as, or ``None`` for rootless work."""
        ...

    @property
    def deployment_environment(self) -> str | None:
        """The deployment environment correlation tag requests carry, or ``None``."""
        ...

    def for_workload(self, workload_uid: str) -> WyrdClient:
        """Return a client that runs as the exact Service root ``workload_uid``.

        The returned client shares this client's credential and connection
        pools but keeps its own token cache: an API key or workload token
        requests the root in its exchange and every renewal, and every request
        carries it as ``x-wyrd-workload-uid``. No network call is made; the
        server validates the root on first use.

        Args:
            workload_uid: the exact Service Card UID to run as.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` when ``workload_uid`` is
                not a UUIDv7.
        """
        ...

    def access_token(self) -> str:
        """Return a current bearer for this client's credential.

        Hand it to a third-party client, such as an OpenAI SDK pointed at the
        Gateway. The token is renewed in Rust when it nears expiry, so call
        this again rather than holding the value.

        Raises:
            WyrdError: the server's stable code when it refuses the credential.
        """
        ...

    @property
    def http_auth(self) -> HttpAuth:
        """An ``httpx.Auth`` / ``httpx2.Auth`` that authenticates to Wyrd as this client.

        Hand it to any stock client built on ``httpx`` or ``httpx2``: the
        OpenAI and Anthropic SDKs through ``http_client=httpx2.Client(auth=...)``,
        google-genai, or an MCP client against ``/mcp``. Each request drops
        ``Authorization``, ``x-api-key``, and ``x-goog-api-key``, which on a
        client wired to Wyrd hold only a placeholder provider key, and carries
        ``X-Wyrd-Access-Token: Bearer <token>`` from ``access_token()``, asked
        for on that request. The async flow renews off the event loop.

        Raises:
            ImportError: ``httpx`` or ``httpx2`` is missing; install
                ``wyrd-ai[gateway]``.
        """
        ...

    def on_behalf_of(
        self,
        subject_token: str,
        audience: Literal["wyrd", "bifrost"] = "bifrost",
    ) -> WyrdClient:
        """Return a client that acts for the holder of ``subject_token``.

        The server issues a short-lived token whose subject is the inbound
        principal, whose actor is this client, and whose permissions are the
        intersection of both. The first RFC 8693 exchange runs here, so a
        refusal raises at the call site; the returned client keeps the
        delegated token in memory only, re-exchanges before expiry, and shares
        this client's connection pools.

        Args:
            subject_token: the inbound principal's access token.
            audience: where the delegated token is accepted: ``"bifrost"``
                for the Bifrost ingest and query surfaces only, or ``"wyrd"``
                for every Wyrd tenant surface.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` for an unknown audience, or
                the server's stable code when the exchange is refused, such as
                an invalid subject or actor token or a policy denial.

        """
        ...

__all__ = ["WyrdClient"]
